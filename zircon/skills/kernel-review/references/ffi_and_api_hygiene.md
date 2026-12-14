# Cross-cutting FFI, API, dead-code, and pinning hygiene

Canonical checklist shared by Step 3b (Tier 2 manual C++ to Rust parity), Step
4b (Tier 2 Zircon kernel review checklist), Step 7 (Tier 2 unsafe Rust and
provenance), and Step 8 (Tier 1 code formatting).

## FFI shim and facade ownership

*   `extern "C"` FFI shims (`cpp_*` / `rust_*`), `*_ffi.{cc,h,rs}` declarations,
    and opaque Rust facade types (`OpaqueFacade`) must live in the **callee**
    module or subsystem that owns the underlying C++ API or type (e.g., KASAN
    helpers in `lib/instrumentation/asan`, arch quirks in `arch_rs`), never in a
    caller's local `*_ffi.{cc,rs}` or an unrelated module, even if adding or
    extending a `-rs` target in the owning subsystem is needed.
*   When the callee already has a Rust module, its
    `zr::define_opaque_storage_ffi!` storage type and the method shims over that
    storage also belong in that module (not in the first caller that needs
    them), so every caller shares one definition.
*   Before introducing a new opaque facade, FFI wrapper, or `bindgen`-backed
    struct, search the tree to ensure a facade or Rust implementation does not
    already exist in another module. When an API is already implemented in Rust
    (including per-arch code under `#[cfg(target_arch = ...)]`), call or
    re-export the Rust function directly rather than routing Rust ->
    `extern "C"` -> Rust.

## FFI boundary files and encapsulation

1.  **Naming and separation**: Name FFI boundary files with underscores
    (`foo_ffi.cc`, `foo_ffi.h`, `foo_ffi.rs`), not hyphens (`foo-ffi.cc`).
    `*_ffi.rs` files must strictly contain `extern "C"` declarations and thin
    C++ <-> Rust proxy entry points (`rust_*` / `cpp_*`). New Rust domain types,
    helper functions, and inherent `impl` blocks belong in the primary module
    (`foo.rs`), not `foo_ffi.rs`.
2.  **Encapsulate raw bindings**: Callers outside a type's defining module (or
    higher-level methods) must not call raw `bindings::cpp_*` / `ffi::cpp_*`
    functions directly on a Rust wrapper type; expose and call methods on the
    Rust type itself.
3.  **Prefer references in `rust_*` trampolines and preserve `RefPtr` / `const`
    contracts**:
    *   When C++ passes a non-null pointer to an initialized `#[repr(C)]`,
        `Freeze` Rust type (e.g., `Deadline`), take `&T` / `&mut T` directly in
        the `extern "C" fn` signature (and `const T&` / `T&` in C++) rather than
        `*const T` / `*mut T` (or a `c_void` bindgen alias) with manual null
        checks and casts.
    *   When C++ forwards `const fbl::RefPtr<T>&` to a Rust FFI function taking
        `&T`: if `nullptr` was previously valid (e.g., returning `false`),
        preserve `ptr && rust_fn(*ptr)` instead of unconditionally dereferencing
        `*ptr`; if `nullptr` is invalid, keep `DEBUG_ASSERT(ptr)` (or `&*ptr`)
        rather than `ptr.get()`, which drops `RefPtr::operator->()`'s debug null
        check.
    *   Preserve `fbl::RefPtr<ConcreteSubType>` (in ported fields, parameters,
        and returns) as `Option<RefPtr<ConcreteSubType>>` rather than an
        untyped, unowned `Option<NonNull<Dispatcher>>`, which drops both the
        reference count and the concrete type.
    *   Match C++ `const` / non-`const` on both sides of every `rust_*` /
        `cpp_*` prototype (`const T*` with `*const T` / `&T`, `T*` with
        `*mut T` / `&mut T`), apart from the interior-mutability case below.
    *   In C++ `extern "C"` declarations for logically mutating methods on
        opaque Rust types, take non-`const` `T*` (even if Rust takes `&T` via
        interior mutability) so non-`const` C++ wrapper methods do not trigger
        `clang-tidy` `readability-make-member-function-const`.
4.  **Keep C++ convenience overload delegation in C++**: When C++ overloads
    (e.g., `WaitQueue::Block`) simply forward to a single canonical C++ method
    (`BlockEtc`), keep the overloads delegating in C++ and only route the
    canonical method across FFI (`rust_*`), avoiding extra FFI entry points and
    `TA_NO_THREAD_SAFETY_ANALYSIS` annotations in C++ headers.
5.  **DRY FFI struct marshalling**: When multiple `rust_*` trampolines convert
    between a Rust struct and a `bindgen`/FFI struct, factor the conversion into
    `From<RustType> for bindings::FfiType` (or a helper) rather than duplicating
    field-by-field marshalling.
6.  **Pin enums passed by value across FFI as raw integers on the C++ side**:
    Pass enums by value as C++ <-> Rust function arguments and returns using
    fixed-width integers (layout-mirrored `#[repr(C)]` structs may still embed
    `#[repr(u8)]` / `#[repr(i32)]` enums per
    [Explicit repr and OpaqueStorage safety](#explicit-repr-and-opaquestorage-safety)).
    Pin both `sizeof(E)` and every discriminant where the C++ definition is
    visible in the `*_ffi.cc` file or header -- e.g.,
    `static_assert(sizeof(E) == 1)` and `static_assert(V == N)` (or
    `static_assert(static_cast<int>(Cpp::E::V) == N)` for `enum class`), wrapped
    in `LINT.IfChange` / `LINT.ThenChange` naming the Rust mirror (as in
    `zircon/kernel/kernel/thread_ffi.cc`). A Rust-only assert comparing a Rust
    constant against a literal is self-referential and cannot notice the C++
    enum changing. Convert the raw discriminant exactly once at the `*_ffi.rs`
    edge with a validated `from_raw`, so domain code never handles raw integers
    and never transmutes an unvalidated value into a Rust `enum`.
7.  **Acquire C++ `TA_REQ` capabilities inside the `cpp_*` shim**: When a C++
    method requires a capability only for the duration of the call
    (`TA_REQ(preempt_disabled_token)`, a lock, a chain lock), construct the C++
    guard (`AutoPreemptDisabler`, `Guard<...>`, `SingleChainLockGuard`) inside
    the single-call `cpp_*` shim so Clang thread-safety analysis keeps checking
    the call. Do not acquire the Rust mirror in the caller
    (`AnnotatedAutoPreemptDisabler`, a Rust lock guard) and mark the shim
    `TA_NO_THREAD_SAFETY_ANALYSIS`. A guard construction plus the one forwarded
    call still counts as a single-call shim.

## Global variables across FFI

1.  When Rust needs to read or write a C++ global or static variable, prefer
    giving the C++ variable `extern "C"` linkage and binding it directly in Rust
    with `unsafe extern "C" { #[link_name = "..."] static ...; }` rather than
    writing trivial `cpp_get_*` / `cpp_set_*` C++ FFI accessor functions.
2.  Never define a duplicate Rust `static` alongside an existing C++ global
    variable without linking them via `#[link_name = "..."]`. There must only
    ever be a single source of truth for global state during incremental
    porting.

## Explicit repr and OpaqueStorage safety

*   Any Rust enum or struct whose layout or size is mirrored by C++
    `OpaqueStorage<SIZE, ALIGN>` must carry an explicit `#[repr(C)]`,
    `#[repr(u8)]`, `#[repr(C, u8)]`, or `#[repr(transparent)]` attribute
    (preferring `#[repr(transparent)]` on single-field newtype wrappers like
    `CriticalMutex` or `AutounsignalEvent` so call-ABI representation also
    matches) rather than relying on unspecified `repr(Rust)` layout or using
    `#[allow(improper_ctypes_definitions)]` on FFI functions to suppress
    warnings, and must `zr::static_assert!` both `size_of` and `align_of`
    against C++.
*   On the C++ side, replacing non-trivial fields (such as `fbl::RefPtr`) with
    `OpaqueStorage` inside a `public` struct gives it implicitly trivial
    default/copy/move constructors and destructor (risking uninitialized storage
    or shallow-copying an owned Rust `RefPtr`); hide `OpaqueStorage` privately
    or `= delete` copy/move operations and restrict construction.
*   Init-only opaque storage (a `zr::define_opaque_storage_ffi!` type, which
    generates only `init`) never runs the C++ destructor. Pair it with
    `static_assert(ktl::is_trivially_destructible_v<T>)` next to the C++
    size/alignment asserts, or add a `cpp_*_destroy` shim called from `Drop` /
    `PinnedDrop`.

## Pinning fidelity and soundness

*   Inside a `#[pin_data]` struct, never use an unannotated
    `PhantomData<PhantomPinned>` (which leaves the generated `Unpin` impl
    active) or a bare `#[pin] _pin: PhantomPinned` on types reachable from
    `extern "C"` signatures (which triggers `rustc`'s `improper_ctypes` lint).
    Use `#[pin] _pin: PhantomData<PhantomPinned>` (or another FFI-safe `#[pin]`
    field that is `!Unpin`), and remove redundant `PhantomData<PhantomPinned>`
    marker fields once the struct already has other `#[pin]` fields that make it
    `!Unpin`.
*   Verify that structs mirroring address-sensitive C++
    `DISALLOW_COPY_ASSIGN_AND_MOVE` types whose fields are otherwise `Unpin`
    (e.g., `AtomicPtr<T>`) still opt into `#[pin_data]` + `!Unpin` and are
    marked `#[pin]` in parents.
*   When a `!Unpin` / `#[pin_data]` type is pin-initialized in place inside a
    `kalloc::Box`, `MaybeUninit` slot, or C++ `OpaqueStorage` FFI initializer
    (taking `*mut MaybeUninit<T>` or `&mut MaybeUninit<T>`), retain
    `Pin<kalloc::Box<T>>` and use public `pin_init` APIs (`Box::try_pin_init`,
    `MaybeUninit::write_pin_init`) rather than stripping `Pin` into a plain
    `kalloc::Box<T>` or calling `#[doc(hidden)]` `__pinned_init` manually.
*   When interior mutability (`OpaqueBytes`, `UnsafeCell`, atomics) allows
    relaxing a method on an address-sensitive or intrusive type from
    `Pin<&mut Self>` to a shared reference, keep the receiver as
    `self: Pin<&Self>` rather than `&self`.
*   Verify `PinnedDrop::drop(self: Pin<&mut Self>)` does not violate `# Safety`
    aliasing claims while background threads still hold `&Self`.

## Shared definitions, bindgen, and kernel libc wrappers

1.  Do not manually redeclare constants, bitflags, structs, register/MMU
    definitions, or `.S` assembly entry points from `sdk/lib/...`,
    `zircon/system/public/...` (e.g., `zbi-format`), or shared internal
    kernel/arch headers (e.g., `<arch/x86/mmu.h>`,
    `<page_tables/x86/constants.h>`, `secondary.S` paddr helpers, `exceptions.S`
    handlers, or `arch_rs` `xgetbv`/`xsetbv`/`x86_cpu_ibpb`) inside callers or
    `*_ffi.rs` files; use existing crates in `sdk/lib/rust`, or bind and
    re-export them from the owning `arch_rs` or subsystem library.
2.  When `bindgen` is used, follow standard Fuchsia bindgen workflows rather
    than ad-hoc checked-in copies paired with `LINT.IfChange` /
    `LINT.ThenChange` comments against C headers.
3.  Do not place Rust constant or type definitions in `raw_lines` inside
    `kernel_bindgen_crate` (`BUILD.gn`); define them in a `.rs` module file.
4.  Define object sizes and offsets in `object-constants.h` symbolically
    relative to base constants (e.g., `kBaseOffset + kBaseSize`) rather than
    hardcoded magic numbers.
5.  Never add new Rust FFI shims around legacy kernel `libc` C functions (e.g.,
    `rand()`/`srand()` in `zircon/kernel/lib/libc/src/`); use native in-tree
    Rust crates and kernel facilities instead (e.g., `rand::rngs::SmallRng`
    seeded via `global_prng::draw`).

## Orphaned FFI, header, build, and doc dead-code audit

Audit both the modified module and collaborating modules for code or doc links
made dead by the change, **without deleting cohesive, tested general-purpose
APIs from shared foundational library crates** (`fbl`, `zr`, `ksync`, `sync`,
such as `WavlTree` traversal methods and their unit tests) merely because one
downstream subsystem stopped calling them.

1.  **Dead methods, FFI shims, orphaned comments, and `#![allow(dead_code)]`**:
    Omit `pub` on `#[unsafe(no_mangle)]` `rust_*` FFI entry points
    (`#[unsafe(no_mangle)]` already exports the symbol at link time for C++,
    while `pub` pollutes `pub mod` Rust APIs and inline `mod tests` can access
    private items via `use super::*`). Remove dead C++ declarations, overloads,
    lockdep tokens, uncalled C++ `AssertLayout()` helpers, `.cc` forwarding
    shims, orphaned Doxygen or block comments left above unrelated declarations,
    `rust_*` / `cpp_*` FFI entry points, duplicate `zr::static_assert!` checks
    across files, unused `#[derive(Default)]` attributes, unused linker
    `static`s, and unused Rust methods (including dead helpers masked by
    crate-level `#![allow(dead_code)]`). Tighten remaining Rust functions'
    visibility: private (`fn`) for single-file items, `pub(super)` for items
    shared only with the parent or a sibling module (e.g., `foo.rs` and
    `foo_ffi.rs`), and plain `pub` for anything wider inside `zircon/kernel/`
    (one crate, where `pub(crate)` equals `pub`); keep `pub(crate)` for
    standalone library crates. Gate test-only or arch-only helpers/statics
    behind `#[cfg(ktest)]` or `#[cfg(target_arch = ...)]` (guarding non-arch C++
    FFI headers/GN sources with `#ifndef ARCH_...` and
    `if (current_cpu != ...)`).
2.  **Orphaned FFI-only parameters, two-step initializers, and conversion
    helpers**: Remove Rust helpers or parameters that only existed to serve
    removed C++ FFI callers (e.g., C++-supplied `now` timestamps on
    `*_with_ticks` wrappers, unused `as_raw`/`from_raw` methods, or unused
    parameters on manual `rust_*_init` functions), and retire FFI-shaped
    two-step `&mut Self` initializers and FFI-only `#[repr(C)]`/slice shims on
    surviving Rust types per Section 3.13 of
    [cpp-to-rust-rubric](../../cpp-to-rust-rubric/SKILL.md).
3.  **Layout-only C++ types and `OpaqueStorage`**: When C++ no longer
    constructs, embeds, or takes `sizeof(T)` of a ported type (only passing
    `T&`/`T*`) or no longer uses an auxiliary struct/enum across FFI (`Stats`,
    `State`, `StateLayout`, `OpaqueStorage` fields), remove the C++ definitions,
    `bindgen` allowlist entries, and `zr::static_assert!` checks that kept them
    alive solely for layout assertions.
4.  **Empty `*_ffi.h` headers, unused `#include`s/`deps`, and stale `bindgen`
    rules**: Delete emptied `*_ffi.h` headers, remove unused `#include`s
    (including unused umbrella `#include`s in shared `test_helper.h` headers)
    and forward declarations from modified `.h`/`.cc` files, prune unused C++
    `deps` and stale single-file `source_set`s in `BUILD.gn`, migrate `BUILD.gn`
    `deps` from C++ `source_set`/`:headers` targets to `-rs`/`_rs` Rust targets
    when callers move to Rust (e.g., `"//src/lib/lazy_init:lazy_init_rs"` rather
    than `"//src/lib/lazy_init"`), and omit disallowed `output_name`/`edition`
    args, redundant `function_allowlist = []`, or unreachable `type_blocklist`
    entries (under `--no-recursive-allowlist` + `opaque_types`) in
    `kernel_bindgen_crate` (`BUILD.gn`).
5.  **Documentation link and identifier hygiene (`doc_checker`, `*.md`)**: When
    `.cc`/`.h`/`.rs` files are deleted, moved, or ported, or type names change,
    search `docs/` and in-tree Markdown files (`README.md`, `DESIGN.md`,
    `.agents/` skill/agent docs) for stale type names, code examples, links to
    deleted/moved paths, or line anchors (e.g., `/zircon/kernel/.../foo.cc#28`)
    and update them so `doc_checker` passes in CQ. Also verify that generated
    documentation files (e.g., `docs/gen/boot-options.md`) are never edited
    independently of their generator source (such as
    `zircon/kernel/lib/boot-options/src/lib.rs`) and are validated with the
    corresponding check target (e.g., `:check-markdown`).

## API, complexity, and comment hygiene

*   **No complexity regressions or redundant APIs**: Flag $O(1)$ C++ container
    operations (such as intrusive list `splice`, `size`/`len`, or tree
    traversals) degraded into $O(N)$ traversals in Rust, `Option<&T>` parameters
    where `None` is invalid (prefer `&T`/`&mut T`), newly added methods that
    duplicate an existing accessor (including methods exposed via `Deref`), and
    verbose repeated module paths where a `use` import suffices.
*   **Semantic return types and single-source-of-truth parameters**: Prefer a
    dedicated `enum` or named `#[must_use]` result struct over overloading
    `Result<T, E>` with sentinel values (e.g., `Result<(), cpu_num_t>` encoding
    `INVALID_CPU` vs `curr_cpu` vs holder) or returning raw `compare_exchange`
    `Result<Token, Token>` / stripping semantic classification helpers
    (`ChainLockResult::Cycle`) on cold paths where codegen is identical. Avoid
    passing redundant parameters to a helper when a downstream slow path
    discards the parameter and reconstructs it from another argument; derive it
    once from the single source of truth.
*   **No unnecessary bounds on generic structs (`C-STRUCT-BOUNDS`)**: Put trait
    bounds on the `impl` blocks that need them, not on the generic `struct`
    definition, unless a field type or the `Drop` impl requires the bound.
*   **Comment preservation and accuracy in ported or moved comments**:
    *   Preserve non-obvious inline "why" comments from deleted `*_ffi.{cc,rs}`
        files when inlining calls into callers.
    *   Fix stale cross-references to deleted C++ headers (e.g., `"Must match
        foo.h"`) and broken relative/positional warnings in modified or pruned
        headers (e.g., `"See WARNING above"` when the referenced block was
        deleted or moved).
    *   Update C++ PascalCase method names (e.g., `Wait`, `Post`, `Block` ->
        `wait`, `post`, `block`), stale field/parameter names (e.g.,
        `|foo_level|` -> `` `foo_pages` ``), and removed getter/setter
        references to match the current Rust/C++ code, and convert C++ pipe
        syntax (`|var|`) to Rustdoc Markdown backticks (`` `var` ``) or
        intra-doc links (`[`Foo`]`).
    *   When referencing methods not yet ported to Rust (e.g., in a layout-only
        or partial port), use their actual existing C++ class and method name
        (e.g., `Mutex::AcquireContendedMutex`) rather than inventing a future
        Rust name that does not exist in the CL.
*   **`TODO` format**: Require a `TODO(https://fxbug.dev/...):` prefix (with a
    bug URL or owner to satisfy `clang-tidy`'s `google-readability-todo` check)
    on all `TODO` markers, including mid-line markers such as `// FOO TODO:` and
    comments noting temporary FFI exports, shims, manual struct mirrors, or
    trait impls that can be removed once remaining C++ callers are ported.
