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
    *   On hot paths and the inline helpers they call, prefer
        `debug_assert!(a != b)` / `debug_assert!(a == b)` over
        `debug_assert_ne!` / `debug_assert_eq!` to avoid SafeStack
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
    (`cpp_*` / `rust_*`), `*_ffi.{cc,h,rs}`, `OpaqueFacade` types, and
    `zr::define_opaque_storage_ffi!` storage in the **callee** subsystem that
    owns the underlying C++ API, never in a caller's local `*_ffi.{cc,rs}`.
    Search the tree for existing facades/Rust impls first and never route Rust
    -> `extern "C"` -> Rust.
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
    *   Pass enums by value across FFI as fixed-width integers pinned by C++
        `sizeof` / value `static_assert`s under `LINT.IfChange` (converting once
        via `from_raw` at `*_ffi.rs`), and construct single-call `TA_REQ` C++
        guards inside `cpp_*` shims instead of `TA_NO_THREAD_SAFETY_ANALYSIS`
        (see
        [`zircon/skills/kernel-review/references/ffi_and_api_hygiene.md`](skills/kernel-review/references/ffi_and_api_hygiene.md)).
    *   Keep `fbl::RefPtr<ConcreteSubType>` as
        `Option<RefPtr<ConcreteSubType>>` (not `Option<NonNull<Dispatcher>>`),
        match C++ `const`-ness across prototypes, and call `opt.reset()` in
        `cpp_*_take_*` shims that move out of an `optional`.
*   **Explicit `#[repr(...)]` and `OpaqueStorage`**: Any Rust type mirrored by
    C++ `OpaqueStorage<SIZE, ALIGN>` must specify `#[repr(C)]`, `#[repr(u8)]`,
    `#[repr(C, u8)]`, or `#[repr(transparent)]` (never rely on `repr(Rust)` or
    `#[allow(improper_ctypes_definitions)]`) and assert `size_of` + `align_of`
    with `zr::static_assert!`. Hide `OpaqueStorage` privately (or `= delete`
    copy/move) on C++ structs replacing non-trivial fields. Init-only opaque
    storage needs `static_assert(ktl::is_trivially_destructible_v<T>)` or a
    `cpp_*_destroy` shim.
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
    *   In `PinnedDrop::drop`, derive any enclosing C++ pointer via
        `wrapping_byte_sub` *before* `self.project()`, and keep an upfront
        `canary.assert()` whenever the body depends on valid state (see
        [`zircon/skills/kernel-review/references/concurrency_and_provenance.md`](skills/kernel-review/references/concurrency_and_provenance.md#provenance-review)).
*   **Self-destructing sync primitives and borrow lifetimes**:
    *   Never hold `&Self`, `&Thread`, or a lifetime-unified lock guard across a
        blocking, rescheduling, page-fault, deferred-delete, VM-exit, or
        lock-release call where another CPU or scheduler path may mutate or
        destroy the object. Keep `*mut Thread` across blocking loops and project
        fields through raw subfield-pointer accessors instead of forming
        whole-struct `unsafe { &*thread }` temporaries unless interrupts are
        disabled and every lock needed to exclude concurrent `&mut` subfield
        borrows is held (see
        [`zircon/skills/kernel-review/references/concurrency_and_provenance.md`](skills/kernel-review/references/concurrency_and_provenance.md#provenance-review)).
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
*   **Deferred teardown**: Defer destroying owning pointers (`RefPtr`,
    `HandleOwner`, `UniquePtr`, `kalloc::Box`) outside spinlock, IRQ-off, or
    preempt-disabled scopes -- and outside any lock when dropping may run a
    blocking, lock-taking, or re-entrant destructor (see
    [`zircon/skills/kernel-review/references/concurrency_and_provenance.md`](skills/kernel-review/references/concurrency_and_provenance.md)).

## Unsafe Rust and Safe API Soundness

*   **No safe API loopholes**: Every `pub fn` or `extern "C" fn` whose
    `// SAFETY:` relies on unchecked caller, boot-phase, interrupt, or CPU-state
    preconditions **must** be marked `unsafe` with a `# Safety` doc comment.
    Preconditions required for soundness on safe APIs must use release-build
    `assert!()`, never `debug_assert!()`.
*   **Lock tokens and lock checks** (see
    [`zircon/skills/kernel-review/references/unsafe_rust_checklist.md`](skills/kernel-review/references/unsafe_rust_checklist.md)):
    *   `LockClass` is per type: `&self` helpers taking a bare `LockToken` for
        `KCell` access must be `unsafe fn` or take projected fields.
    *   Uncontended `KMutex` / `CriticalMutex` / `BrwLock` acquisition uses
        `debug_assert!` only; unconditional `assert_no_transaction_active()`
        panics belong in `# Panics`, not `# Safety`.
*   **Secrets**: Keep inline secret types `!Unpin` (`#[pin_data(PinnedDrop)]`
    with `#[pin] _pin: PhantomData<PhantomPinned>`), construct via `PinInit`,
    and scrub with `explicit_memory::mandatory_memset` (or `ptr::write_volatile`
    for single words); opaque C crypto wrappers scrub `size_of_val(&self.ctx)`
    on drop (see
    [`zircon/skills/kernel-review/references/unsafe_rust_checklist.md`](skills/kernel-review/references/unsafe_rust_checklist.md)).
*   **FFI slices, out-buffers, and signed returns**: Use
    `zr::slice_from_raw_parts[_mut]` (not `core::slice::from_raw_parts[_mut]`)
    when C/FFI pointers may be null with `len == 0`. Prefer
    `&mut [MaybeUninit<u8>]` for uninitialized output byte buffers. Never cast
    signed C/FFI returns (`c_int`/`ssize_t`) directly `as usize` without
    clamping `< 0`. When a raw `*mut T` becomes `&mut T` / `&mut [T]`,
    `# Safety` must require memory that is initialized and valid for reads and
    writes.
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
        `#[unittest::test]`) for bug fixes and behavioral changes, verified to
        fail pre-fix on `lk_debug_level_0` with lockdep disabled (see
        [`zircon/skills/kernel-review/references/zircon_checklist.md`](skills/kernel-review/references/zircon_checklist.md)).
    *   In kernel unit tests, use `unittest::assert_*` / `expect_*` /
        `unwrap_ok!` (wrapping spawned `extern "C"` threads in
        `unittest::subtest!`), never `core::assert!`, `.unwrap()`, or
        `.expect()`. Use non-short-circuiting `expect_*!` (gating dependent
        `unsafe` behind `if cond`) while IRQs are off or spinlocks are held, and
        short-circuiting `assert_*!` / `unwrap_ok!` before `unsafe` elsewhere.
        Give waits deadlines and register `core::mem::DropGuard` cleanup
        before early returns.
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
*   **Userspace blast radius**: When a kernel change updates userspace code or
    tests, audit all callers across `sdk/`, `src/`, `zircon/system/`,
    `third_party/`, and sibling repos/languages; keep ABI-visible (SDK/prebuilt)
    changes dual-kernel compatible and document ordering in the commit message
    (see
    [`zircon/skills/kernel-review/references/zircon_checklist.md`](skills/kernel-review/references/zircon_checklist.md)).
*   **`LINT.IfChange`**: Update every `LINT.ThenChange` target (including
    mirrored comments) with the guarded block; only omit an update with a
    human-confirmed column-0 `NO_IFTTT=<reason>` line (never add `NO_IFTTT`
    unilaterally; see
    [`zircon/skills/kernel-review/references/formatting_and_lint.md`](skills/kernel-review/references/formatting_and_lint.md)).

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

## Core tests

`fx core-tests` runs Zircon core tests and is a good way to verify that
Zircon core tests have not regressed.

## Changing syscall structs

Never change the layout, size, or field meaning of a struct that crosses the
Zircon syscall boundary in place (for example, the `zx_info_*_t` structs used
by `zx_object_get_info()`, or anything under `zircon/system/public/zircon/` or
`sdk/rust/zx-types`). Instead, add a new versioned struct and keep the old one
until no callers use it. Before you make such a change, read
[`docs/development/kernel/syscall_struct_versioning.md`](../docs/development/kernel/syscall_struct_versioning.md).
