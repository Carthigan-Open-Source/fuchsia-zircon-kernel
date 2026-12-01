# Zircon Agent Guide

This guide captures high-impact Zircon kernel and library authoring invariants
on top of the repository-wide rules in [`//AGENTS.md`](../AGENTS.md). It
distills the rewrite-preventing rules enforced by
[`/kernel-review`](skills/kernel-review/SKILL.md) so coding agents avoid
structural mistakes upfront rather than fixing them in review loops.

When working on concurrency, raw pointers, `unsafe` Rust, FFI boundaries, or
C++-to-Rust ports, consult the canonical checklists before finalizing:

*   C++-to-Rust porting rubric:
    [`skills/cpp-to-rust-rubric/SKILL.md`](skills/cpp-to-rust-rubric/SKILL.md)
    and
    [`skills/kernel-review/references/cpp_to_rust_checklist.md`](skills/kernel-review/references/cpp_to_rust_checklist.md)
*   FFI, API, dead-code, and pinning hygiene:
    [`skills/kernel-review/references/ffi_and_api_hygiene.md`](skills/kernel-review/references/ffi_and_api_hygiene.md)
*   Concurrency and Rust provenance:
    [`skills/kernel-review/references/concurrency_and_provenance.md`](skills/kernel-review/references/concurrency_and_provenance.md)
*   Zircon `unsafe` Rust soundness:
    [`skills/kernel-review/references/unsafe_rust_checklist.md`](skills/kernel-review/references/unsafe_rust_checklist.md)
*   Zircon kernel & formatting hygiene:
    [`skills/kernel-review/references/zircon_checklist.md`](skills/kernel-review/references/zircon_checklist.md)
    and
    [`skills/kernel-review/references/formatting_and_lint.md`](skills/kernel-review/references/formatting_and_lint.md)

## Hard Kernel Bans and Idioms

*   **Never use `spin_loop()`**: `core::hint::spin_loop()` and
    `std::hint::spin_loop()` are broken on `arm64` emulators and are a blocking
    review violation. Use `arch_rs::r#yield()` in kernel code
    (`libarch::r#yield()` in host/shared builds).
*   **Cold paths and hot-path stack spills**:
    *   Call `core::hint::cold_path()` on rare, slow-path, fallback, error,
        contention, or diagnostic branches inside hot or inline functions.
    *   On hot paths, prefer `debug_assert!(a != b)` / `debug_assert!(a == b)`
        over `debug_assert_ne!` / `debug_assert_eq!` to avoid SafeStack
        address-taking spills. Outline cold multi-argument `dprintf!` /
        `kprintln!` blocks in hot loops into `#[cold] #[inline(never)]` helpers.
    *   Pass small `Copy` structs by value rather than `&SmallStruct` to
        out-of-line helpers on hot paths; on hot structs with large aligned
        buffers, prefer `#[repr(C)]` with hot fields first (`+0x00..+0x7f`).
*   **Fallible allocation**: All kernel allocations must be fallible
    (`kalloc::Box`, `try_new`, `fbl::AllocChecker`, `Status::NO_MEMORY`).
*   **Macros, bitfields, and early-boot statics**:
    *   Qualify types/traits inside `macro_rules!` with `$crate::` and handle
        all three architectures (`x86_64`, `aarch64`, `riscv64`) in
        `cfg_select!`.
    *   Validate packed representation / bitfield limits with
        `zr::static_assert!`.
    *   Prefer `LazyInit<..., lazy_init::NoCheck>` for statics initialized
        unconditionally during early boot (e.g., `LK_INIT_LEVEL_EARLIEST`).

## FFI Boundaries, Layout, and Ownership

*   **Callee owns FFI shims and facades**: Place `extern "C"` shims
    (`cpp_*` / `rust_*`), `*_ffi.{cc,h,rs}`, and `OpaqueFacade` types in the
    **callee** subsystem that owns the underlying C++ API, never in a caller's
    local `*_ffi.{cc,rs}`. Search the tree for existing facades/Rust impls first
    and never route Rust -> `extern "C"` -> Rust.
*   **FFI file hygiene**:
    *   Name FFI boundary files with underscores (`foo_ffi.{cc,h,rs}`), not
        hyphens. Keep `*_ffi.rs` strictly to `extern "C"` declarations and thin
        proxy entry points; put domain types and inherent `impl`s in `foo.rs`.
    *   Omit `pub` on `#[unsafe(no_mangle)]` `rust_*` FFI exports.
    *   Take `&T` / `&mut T` directly in `rust_*` trampolines for non-null
        initialized `#[repr(C)]` `Freeze` types rather than raw pointers with
        manual null checks. Keep C++ convenience overload forwarding in C++ and
        route only the canonical method across FFI.
    *   Share C++ globals directly with `extern "C"` + `#[link_name = "..."]`
        rather than trivial `cpp_get_*`/`cpp_set_*` wrappers, and never define a
        duplicate Rust `static` alongside a C++ global.
    *   Never add new FFI shims around legacy kernel `libc` C functions (e.g.,
        `rand()`/`srand()`); use native in-tree Rust crates/kernel facilities.
*   **Explicit `#[repr(...)]` and `OpaqueStorage`**: Any Rust type mirrored by
    C++ `OpaqueStorage<SIZE, ALIGN>` must specify `#[repr(C)]`, `#[repr(u8)]`,
    `#[repr(C, u8)]`, or `#[repr(transparent)]` (never rely on `repr(Rust)` or
    `#[allow(improper_ctypes_definitions)]`) and assert `size_of` + `align_of`
    with `zr::static_assert!`. Hide `OpaqueStorage` privately (or `= delete`
    copy/move) on C++ structs replacing non-trivial fields.
*   **For unported C++ `fbl::RefCounted` bindgen types**: Wrap
    `Opaque<bindings::T>` and manually implement `HasRefCount` and `Recyclable`;
    never use `fbl::impl_opaque_ref_counted_facade!` on a bindgen-backed type.
*   **Dead-code cleanup**: Remove dead `rust_*`/`cpp_*` shims, emptied
    `*_ffi.h` headers, layout-only C++ mirrors no longer needed by C++, unused
    `#include`s/`deps`, and stale links in `docs/` or `*.md` files (without
    deleting cohesive general-purpose APIs from shared crates like `fbl`, `zr`,
    `ksync`).

## Pinning, Concurrency, and Provenance

*   **Pinning**:
    *   Inside `#[pin_data]`, use `#[pin] _pin: PhantomData<PhantomPinned>` (not
        unannotated `PhantomData<PhantomPinned>` or bare `#[pin] PhantomPinned`
        across FFI), and omit redundant `_pin` markers once another `#[pin]`
        field is already `!Unpin`.
    *   Retain `Pin<kalloc::Box<T>>` and use public `pin_init` APIs
        (`Box::try_pin_init`, `MaybeUninit::write_pin_init`) rather than
        stripping `Pin` or calling `#[doc(hidden)]` `__pinned_init`.
    *   Use `self: Pin<&Self>` (not `&self`) when relaxing methods on
        address-sensitive or intrusive types to shared references.
*   **Self-destructing sync primitives and borrow lifetimes**:
    *   Never hold `&Self`, `&Thread`, or a lifetime-unified lock guard across a
        blocking, rescheduling, VM-exit, or lock-release call where another CPU
        or scheduler path may mutate or destroy the object. Keep `*mut Thread`
        across blocking loops and form short-lived `unsafe { &*thread }`
        references per non-blocking call.
    *   On sync primitives (`Mutex`, `Event`, `Semaphore`, `WaitQueue`) where a
        `&self` unlock/signal lets another CPU immediately destroy the object
        before `&self` returns, ensure **zero `Freeze` bytes** on fields mutated
        at init/drop (wrap `Canary` magic and similar fields in `UnsafeCell`).
*   **Strict Provenance**:
    *   Never round-trip `*mut T` / `NonNull<T>` through `&T` (e.g.,
        `&T as *const T as *mut T` or auto-deref `Pin<UniquePtr<OpaqueFacade>>`
        to `&Self`, which shrinks 0-byte facade provenance to `[addr, addr)`).
        Use `.as_ptr()`, `UnsafeCell::get()`, `OpaqueBytes::get()`, or
        `core::ptr::from_ref`/`from_mut` with `.cast*()`.
    *   Use `AtomicPtr<T>` / `zr::AtomicConstPtr<T>` with `.map_addr(...)` for
        tagged pointer atomics (not `AtomicUsize`). Use `.expose_provenance()`
        when writing pointers into hardware/VMCS registers.
    *   Finish all `Pin::as_mut().project()` mutations *before* deriving raw
        callback pointers. Do not `#[derive(Recyclable)]` if concurrent
        callbacks may hold `&Self` until unregistered. Never materialize
        `&'static T` (`T: Freeze`) before all early-boot writes to that global
        complete.
*   **Concurrency parity**: Match C++ atomic memory orderings and justify any
    ordering weaker than `SeqCst`. Do not widen lock scopes, hoist atomic loads
    out of branches, eagerly evaluate `ktrace` arguments, or change non-atomic
    C++ fields to `Atomic*` without a genuine concurrent data race.

## Unsafe Rust and Safe API Soundness

*   **No safe API loopholes**: Every `pub fn` or `pub extern "C" fn` whose
    `// SAFETY:` relies on unchecked caller, boot-phase, interrupt, or CPU-state
    preconditions **must** be marked `unsafe` with a `# Safety` doc comment.
    Preconditions required for soundness on safe APIs must use release-build
    `assert!()`, never `debug_assert!()`.
*   **FFI slices, out-buffers, and signed returns**: Use
    `zr::slice_from_raw_parts[_mut]` (not `core::slice::from_raw_parts[_mut]`)
    when C/FFI pointers may be null with `len == 0`. Prefer
    `&mut [MaybeUninit<u8>]` for uninitialized output byte buffers. Never cast
    signed C/FFI returns (`c_int`/`ssize_t`) directly `as usize` without
    clamping `< 0`.
*   **Thread affinity, IRQ re-entrancy, and inline `asm!`**:
    *   Make thread-bound types explicitly `!Send + !Sync`.
    *   Avoid temporary `&mut T` RMW on per-CPU `UnsafeCell` state that an
        interrupt handler can re-entrantly access (use raw `read()`/`write()`).
    *   Never pass `options(nostack)` to `asm!` that modifies page tables or
        stack pointers, and do not `.unwrap()` optional early-boot state in
        panic/halt/reboot paths.
*   **Safety comments**: Place `// SAFETY:` comments strictly immediately above
    `unsafe` blocks/`impl`s, match exact code expressions, and back layout
    assumptions with `zr::static_assert!`.

## Tests, Formatting, Scope, and Commits

*   **Tests**:
    *   Include a regression test (`//zircon/system/utest/core/...` or
        `#[unittest::test]`) for bug fixes and behavioral changes.
    *   In kernel unit tests, prefer `unittest::assert_*` / `expect_*` over
        `core::assert!` / `.unwrap()`. Inside IRQ-disabled or spinlock
        critical sections, **must** use non-short-circuiting `expect_*!`.
    *   Keep existing C++ unit tests (`*_tests.cc`) while C++ headers/FFI
        facades remain; retire them in the same CL only when the C++
        implementation and facades are completely deleted.
    *   When modifying any file under `//zircon/kernel`, build and test `x86`
        plus any modified arch directory and run `core-tests`.
*   **Formatting and comment hygiene**:
    *   Wrap all added `.rs`, `.cc`, and `.h` lines to `<= 100` columns,
        including comments (`//`, `///`, `//!`), strings, and macro bodies
        (which `fx format-code` does not wrap).
    *   Use `///` doc comments on declarations (with blank `///` lines around
        lists), plain `// Safety invariant:` below `///` on private fields,
        `TODO(https://fxbug.dev/...):` on all TODOs, ASCII punctuation only (no
        em-dashes or curly quotes), and no comments referencing deleted C++.
    *   Run `fx format-code` and `fx lint` from the repository root before
        finishing.
*   **Scope and commit messages**: Keep commits focused (do not bundle unrelated
    cleanups or secondary optimizations into ports or lock-free changes). Write
    commit messages with `[tag]`, clear high-level "why" and change-type framing
    (not just a diff summary), and verified `Bug:`/`Test:` footers if present.
