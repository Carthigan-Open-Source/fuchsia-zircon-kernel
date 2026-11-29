---
name: kernel-review
description: Perform evaluation of a CL prior to a human reviewing.
---

# Kernel Review

## Goal

Your goal is to use the following set of steps to evaluate the current git
commit and determine if it is ready for humans to spend time reviewing.

* DO NOT perform edits to the git commit (you may temporarily change the HEAD
  and working tree during investigations, you must put everything back).
* DO NOT upload to or manipulate gerrit in any way unless instructed.

## Process

Iterate through each of the numbered evaluation steps. A step may have a
condition on whether it should be applied or not. If applied, the evaluation
step might produce a report and/or a result. These should be collected and then
handled as per the final Report step at the end. Spawn subagents as applicable
to both parallelize these steps and prevent overflowing the context window.

### Subagent Model Selection & Orchestration

To minimize `pro` model calls without impacting review quality, you are
explicitly instructed to set the `Model` argument in `invoke_subagent` according
to the task type (this serves as explicit authorization to override the default
`"inherit"` model setting):

* **Use `Model: "flash"`** for mechanical, procedural, and tool-heavy steps:
    * **Step 0**: Pre-flight Commit Triage
    * **Step 1**: Commit Message evaluation
    * **Step 2**: Build and Test execution (escalate to `pro` only to diagnose
      complex build/test failures)
    * **Step 5 (Phase A)**: Disassembly extraction (`llvm-objdump` at `HEAD` and
      `HEAD~1` baseline)
    * **Step 9**: Code Formatting checks
* **Use `Model: "inherit"` (or `"pro"`)** for deep semantic, safety, and
  assembly reasoning:
    * **Step 3**: C++ -> Rust conversion (`babeldiff`)
    * **Step 4a**: Upstream Fuchsia Review (`.agents/skills/review/SKILL.md`,
      which spawns its own nested Round-1/Round-2 subagents)
    * **Step 4b**: Zircon Kernel Review Checklist
    * **Step 5 (Phase B)**: Performance and assembly/stack analysis
    * **Step 6**: Concurrency analysis
    * **Step 7**: Provenance analysis
    * **Step 8**: Unsafe Rust review
    * **Final Report**: Overall synthesis and readiness verdict

**Context & Artifact Efficiency Rules:**

1.  **Pass Step 0 context to downstream subagents**: Include the
    repository/revision metadata, commit message, changed file paths, and
    relevant line ranges from Step 0 in every subagent's prompt so `pro`
    subagents do not spend turns running `git status` or `git log` to discover
    the commit contents.
2.  **Write artifacts directly from subagents**: Instruct each subagent that
    produces a report to write its report artifact directly to `<Artifact
    Directory Path>/` (with `UserFacing: true`) and return a concise summary
    plus the artifact path, so the main `pro` agent does not spend extra turns
    re-writing each subagent's report.
3.  **Avoid working-tree / build-directory races**: Any step that mutates the
    build directory or working tree (Step 2 builds, Step 5 `HEAD~1`
    checkout/build, or Step 9 `fx format-code`) must not run concurrently with
    steps reading the working tree during a `HEAD~1` checkout.
4.  **Do not forbid nested subagents in Step 4a**: Never add "no nested
    subagents" or "run checks directly without subagents" guardrails to the Step
    4a prompt. Fuchsia's `.agents/skills/review/SKILL.md` depends on spawning
    isolated Round-1 reviewer subagents and a separate Round-2 challenger
    subagent.

### 0. Pre-flight Commit Triage (`Model: "flash"`)

Spawn a `flash` subagent (or run a single combined inspection if trivial) to
inspect the target commit (`git rev-parse HEAD`, `git log -1`, `git show
--stat`, and the diff; or the `jj` equivalents if `.jj` is present at the
repository root) and return a structured summary containing:

1.  Repository and revision metadata: the target `fuchsia.git` worktree root
    (`<fuchsia_repo_root>`), the owning repository root, its VCS (`git` or
    `jj`), the review `--project` (`fuchsia` or `vendor/google`), and the
    resolved immutable commit hash (e.g., from `git rev-parse HEAD`, not a
    symbolic ref like `HEAD` or `@-`).
2.  The full commit message, subject `[tag]`, `Bug:` footer(s), and `Test:`
    footer(s).
3.  The list of modified files (paths relative to the owning repository root)
    and changed line ranges.
4.  Required build/test architectures for Step 2 (`x86` always, plus any
    arch-specific directories modified, plus any user-requested architectures)
    and whether `//zircon/kernel` is modified.
5.  Applicability flags for conditional steps:
    * **Step 3 (babeldiff)**: Does the commit port existing C++ production code,
      unit/integration tests, or userspace tools/FIDL services to Rust? (If yes,
      list the corresponding C++ and Rust file paths.)
    * **Step 6 (Concurrency)**: Does the diff or affected code involve locks,
      atomics, `UnsafeCell`, `spin_loop` / CPU yield hints, parallelism, or data
      structures shared concurrently across CPUs?
    * **Step 7 (Provenance)**: Does the diff manipulate raw pointers, store
      tagged pointers inside integer/atomic words, notionally implement/run an
      allocator, project pinned structs (`project()`) alongside callback/raw
      pointers, implement or derive `Recyclable` / `UniquePtr` / `RefPtr`
      lifecycle hooks, wrap zero-sized `OpaqueFacade` types, expose `&'static T`
      references to boot-initialized globals, or hold references (`&Thread`,
      `&Self`) across blocking, rescheduling, or VM-exit calls?
    * **Step 8 (Unsafe)**: Does the diff add, modify, or rely on `unsafe`
      blocks, functions, traits, inline `asm!`, `#[pin_data]` / `!Unpin` pinning
      guarantees, panic/halt handlers, or safe APIs in modules that uphold
      safety invariants?

### 1. Commit Message (`Model: "flash"`)

Delegate to a `flash` subagent to evaluate the commit message for suitability
against the following criteria:

1.  Has appropriate [tag] on the subject line.
2.  Has appropriate subject description.
3.  Contains a clear high-level motivation ("why" we are making this change now
    and what purpose it serves) and explicitly frames what kind of change it is
    (e.g., 1:1 C++-to-Rust conversion, non-functional tech-debt cleanup,
    prerequisite refactoring for an upcoming feature, bug fix, or intentional
    behavioral change)—not merely a mechanical line-by-line summary of "what"
    the code diff does.
4.  The commit does not contain changes that seem out of place, bundle unrelated
    subsystem edits, or mix secondary refactorings/optimizations into a port or
    delicate concurrency/lock-free change beyond what the commit message
    motivates.
5.  If the commit message has a Bug: footer check the bug and make sure that it
    exists and is a meaningful bug to use for this commit. It is fine for a Bug:
    footer to be absent.
6.  If the commit message has a Test: footer make sure the tests it references
    relevant and up to date for the current commit contents. It is fine for a
    Test: footer to be absent.
7.  If the CL introduces non-obvious architectural workarounds or helper types
    to guide compiler optimizations or code generation (e.g., `GuardSlot`
    outlining a dead re-initialization path so lock guard acquisition/release
    inline cleanly), verify these are briefly mentioned and motivated in the
    commit message.

Commit messages tend to be fairly subjective. Your report should consider
absence of a [tag], a commit message that looks like a placeholder, a commit
message that catalogues only mechanical "what" details without explaining "why"
or the nature of the change (criterion 3), or substantive out-of-scope changes
bundled into the commit (criterion 4) as serious issues; other wording
preferences should be minor recommendations.

### 2. Build and Test (`Model: "flash"` for execution; `pro` for complex failure diagnosis)

If the user requested to skip building and testing (e.g., "skip build", "no
build/test"), skip this step; otherwise perform it by default.

Delegate the build and test execution to a `flash` subagent:

First determine what architectures to build and test on. Use the following
criteria:

1.  x86 should always be built and tested.
2.  If the commit changes code inside arch specific directories or files then
    also include that architecture. Note that changing common code or files that
    are used by a particular architecture is insufficient to trigger this
    requirement.
3.  If the user specifically requested any additional architectures, include
    them.

Before performing code compilation first examine the commit and determine what
tests are related to the changes and whether the relevant tests / test packages
are included in the build.

Add any missing tests to the build configuration and then perform the build.

Run all the tests you previously determined as related to the change. If there
are ANY changes to the //zircon/kernel directory you must run the full
core-tests test suite.

Once building and testing in this step are complete (and if Step 5 is not
immediately reusing the live Bazel server), run `fx bazel shutdown` to release
open file descriptors held by the Bazel server.

**Failure handling:**

* Any build failures count as a reject for this change being ready to send for
  review.
* If the build and tests succeed (or fail due to an obvious syntax/import typo),
  the `flash` subagent prepares the Step 2 report artifact directly.
* If there are non-trivial build or test failures, the `flash` subagent must
  capture the exact compiler errors or failing test logs and return them so the
  `pro` agent can diagnose the root cause and prepare recommendations on how to
  fix them.

### 3. C++ -> Rust conversion (babeldiff) (`Model: "inherit"`)

If Step 0 determined that this change looks like a Rust implementation of
existing C++ code then perform this step, otherwise skip.

Spawn a `Model: "inherit"` subagent (passing the paired C++ and Rust file paths
from Step 0) to use the babeldiff skill to perform an analysis of the conversion
accuracy and evaluate the following C++-to-Rust porting checks, preparing a
report on its findings:

* **Manual Comment Checks Beyond `babeldiff`**: Because `babeldiff` primarily
  matches top-level function headers, manually verify:
    1.  **Struct Field & Enum Variant Comments**: All doc comments on C++ struct
        fields and enum variants are copied over to the Rust definitions. When
        two C++ types are merged into one Rust type or a struct is moved between
        headers, preserve the doc comments from all source declarations.
    2.  **Non-Trivial Inline "Why" Comments**: Important algorithmic or
        invariant comments inside C++ function bodies are preserved in the Rust
        port.
    3.  **Stale Cross-References & Positional Warnings**: Check for comments
        referencing deleted C++ headers (e.g., `"Must match foo.h"`) or relative
        positions in modified/pruned headers (e.g., `"See WARNING above"` when
        the referenced block was deleted or moved).
    4.  **Adapt Identifiers and Syntax in Ported/Moved Comments**: Update C++
        PascalCase method names (e.g., `Wait`, `Post`, `Block` -> `wait`,
        `post`, `block`), field/parameter names (e.g., `|foo_level|` -> ``
        `foo_pages` ``), and removed getter/setter references inside ported or
        moved comments to match the current Rust/C++ code, and convert C++ pipe
        syntax (`|var|`) to Rustdoc Markdown backticks (`` `var` ``) or
        intra-doc links (`[`Foo`]`). Conversely, when referencing methods in
        comments that have *not* yet been ported to Rust (e.g., in a layout-only
        or partial porting CL), use their actual existing C++ class and method
        name (e.g., `Mutex::AcquireContendedMutex`) rather than inventing a
        future Rust method name (`Mutex::acquire_contended_mutex`) that does not
        exist in the CL.
    5.  **No References or Comparisons to Deleted C++**: Comments in ported Rust
        must state invariants in present terms rather than describing or
        comparing against C++ code deleted in the same CL (e.g., do not cite a
        `DEBUG_ASSERT` from a deleted `.cc` file).
    6.  **Facade Header Comments, Variant Accuracy, & `TODO:` Markers**:
        * New Rust facade methods for unported C++ functions must copy the C++
          `.h` declaration doc comments verbatim rather than inventing new
          summaries.
        * Verify that comments copied between `*_locked` and unlocked variants
          accurately reflect whether the lock was just released, and do not
          reference obsolete lock types (e.g., calling a mutex a spinlock).
        * Use a `TODO(https://fxbug.dev/...):` prefix (with a bug URL or owner
          to satisfy `clang-tidy`'s `google-readability-todo` check) on comments
          noting that a temporary FFI export, shim, manual struct mirror, or
          trait impl can be removed once remaining C++ types/callers are ported.
* **FFI Shim & Facade Ownership (Callee, Not Caller)**: Verify that `extern "C"`
  FFI shims (`cpp_*` / `rust_*`), `*_ffi.{cc,h,rs}` declarations, and opaque
  Rust facade types (`OpaqueFacade`) live in the **callee** module/subsystem
  that owns the underlying C++ API or type (e.g., KASAN helpers in
  `lib/instrumentation/asan`, arch quirks in `arch_rs`)—never in a caller's
  local `*_ffi.{cc,rs}` or an unrelated module, even if adding or extending a
  `-rs` target in the owning subsystem is needed. Before a CL introduces a new
  opaque facade, FFI wrapper, or bindgen-backed struct, search the tree to
  ensure a facade or Rust implementation does not already exist in another
  module; when an API is already implemented in Rust (including per-arch code
  under `#[cfg(target_arch = ...)]`), call or re-export the Rust function
  directly rather than routing Rust -> `extern "C"` -> Rust.
* **`*_ffi.rs` Boundary & Encapsulation**:
    1.  FFI boundary files must be named with underscores (`foo_ffi.cc`,
        `foo_ffi.h`, `foo_ffi.rs`), not hyphens (`foo-ffi.cc`). `*_ffi.rs` files
        must strictly contain `extern "C"` declarations and thin C++ <-> Rust
        proxy entry points (`rust_*` / `cpp_*`). New Rust domain types, helper
        functions, and inherent `impl` blocks belong in the primary module
        (`foo.rs`), not `foo_ffi.rs`.
    2.  Callers outside a type's defining module (or higher-level methods) must
        not call raw `bindings::cpp_*` / `ffi::cpp_*` functions directly on a
        Rust wrapper type; expose and call methods on the Rust type itself.
    3.  **Prefer References in `rust_*` FFI Trampolines & Preserve `RefPtr` /
        `const` Contracts**: When C++ passes a non-null pointer to an
        initialized `#[repr(C)]`, `Freeze` Rust type (e.g., `Deadline`), take
        `&T` / `&mut T` directly in the `extern "C" fn` signature (and `const
        T&` / `T&` in C++) rather than `*const T` / `*mut T` (or a `c_void`
        bindgen alias) with manual null checks and casts. When C++ forwards
        `const fbl::RefPtr<T>&` to a Rust FFI function taking `&T`: if `nullptr`
        was previously valid (e.g., returning `false`), preserve `ptr &&
        rust_fn(*ptr)` instead of unconditionally dereferencing `*ptr`; if
        `nullptr` is invalid, keep `DEBUG_ASSERT(ptr)` (or `&*ptr`) rather than
        `ptr.get()`, which drops `RefPtr::operator->()`'s debug null check. In
        C++ `extern "C"` declarations for logically mutating methods on opaque
        Rust types, take non-`const` `T*` (even if Rust takes `&T` via interior
        mutability) so non-`const` C++ wrapper methods do not trigger
        `clang-tidy` `readability-make-member-function-const`.
    4.  **Keep C++ Convenience Overload Delegation in C++**: When C++ overloads
        (e.g., `WaitQueue::Block`) simply forward to a single canonical C++
        method (`BlockEtc`), keep the overloads delegating in C++ and only route
        the canonical method across FFI (`rust_*`), avoiding extra FFI entry
        points and `TA_NO_THREAD_SAFETY_ANALYSIS` annotations in C++ headers.
    5.  **DRY FFI Struct Marshalling**: When multiple `rust_*` trampolines
        convert between a Rust struct and a `bindgen`/FFI struct, factor the
        conversion into `From<RustType> for bindings::FfiType` (or a helper)
        rather than duplicating field-by-field marshalling.
* **Global Variables Across FFI (`#[link_name]`)**:
    1.  When Rust needs to read or write a C++ global/static variable, prefer
        giving the C++ variable `extern "C"` linkage and binding it directly in
        Rust with `unsafe extern "C" { #[link_name = "..."] static ...; }`
        rather than writing trivial `cpp_get_*` / `cpp_set_*` C++ FFI accessor
        functions.
    2.  Never define a duplicate Rust `static` alongside an existing C++ global
        variable without linking them via `#[link_name = "..."]`—there must only
        ever be a single source of truth for global state during incremental
        porting.
* **Preserve Existing C++ Tests & Verify 1:1 Test Case Parity**:
    1.  Existing C++ unit test files (`*_tests.cc` / `UNITTEST(...)`) must
        **not** be deleted in the same CL that ports a component or adds Rust
        unit tests while C++ headers or FFI facades remain, unless there is a
        fundamental conflict where both cannot coexist—C++ tests validate the
        FFI shims/facades and behavioral parity and should remain in-tree until
        the C++ FFI facades are pruned in a follow-up CL. Conversely, when a CL
        **completely deletes** the C++ implementation and headers (leaving no
        C++ FFI shims or facades to validate) and the Rust test suite exercises
        the full path end-to-end, retire the duplicate `*_tests.cc` file in the
        same CL and give the Rust test suite the canonical `<name>_tests` name
        (without a `_rust` suffix).
    2.  **1:1 Test Case & Parameterized Variant Parity**: Enumerate every `TEST`
        / `UNITTEST` in the C++ test file—and every enum variant or mode in
        parameterized test helpers (e.g., `Signal::kKill` and
        `Signal::kSuspend`)—and verify each is ported to the Rust test suite
        whenever the underlying Rust APIs are available.
    3.  **No Redundant C++ Layout `static_assert`s in `*_tests.cc`**: When
        `zr::static_assert!` (`size_of`, `align_of`, `offset_of!`) in Rust
        already verifies layout against `bindgen`, do not move or duplicate
        C++-only `static_assert(offsetof(...))` checks into `*_tests.cc`.
* **1:1 Struct & State Fidelity**: Verify field-by-field parity between C++
  structs/globals and their Rust counterparts:
    1.  **Type Changes & Atomics Require an Actual Concurrent Race**: Plain C++
        fields or globals must not be silently changed to `Atomic*` (or
        duplicated in a parallel shadow wrapper type like `AtomicFoo` that can
        lose sync with `Foo`) when the C++ original used non-atomic
        reads/writes—especially when `#[unsafe(export_name = "...")]` shares the
        symbol with non-atomic C++ declarations. Changing a non-atomic type to
        `Atomic*` is allowed **only when there is an actual concurrent
        read/write access that would otherwise be a data race (UB) in Rust,
        accompanied by a comment justifying why `Atomic*` is required** (and
        provided it does not add unacceptable benchmark overhead). A comment
        merely explaining why `Ordering::Relaxed` is sufficient on a global
        written once during single-threaded boot before secondary CPUs start
        proves there is *no* concurrent race and does **not** justify `Atomic*`.
        When genuine C++ atomics are ported, prefer matching typed kernel
        atomics (`AtomicCpuMask`, `AtomicBool`, `AtomicPtr<T>`,
        `zr::AtomicConstPtr<T>`) over raw integer atomics.
    2.  **No Dropped Fields, Downgraded Types, or Hand-Rolled Intrusive Lists**:
        Flag any omitted C++ struct fields (even if unused by the functions in
        the current CL), helper types (e.g., `EventLimiter`) replaced with raw
        primitives, or C++ `fbl` intrusive containers (`DoublyLinkedList`,
        `SinglyLinkedList`, `WAVLTree`) replaced with hand-rolled raw-pointer
        linked lists when Rust `fbl` intrusive containers exist. Defer
        cross-object API/ownership restructures until the C++ counterparts are
        fully removed unless strictly required to avoid UB in Rust.
    3.  **Derived Default Values**: Ensure default values derived from C++
        struct initializers or configuration objects (e.g.,
        `BootOptions{}.pmm_checker_action`) are not replaced with hardcoded
        constants in Rust.
    4.  **Explicit `#[repr(...)]` & C++ `OpaqueStorage` Special-Member Safety**:
        Any Rust enum or struct whose layout or size is mirrored by C++
        `OpaqueStorage<SIZE, ALIGN>` must carry an explicit `#[repr(C)]`,
        `#[repr(u8)]`, `#[repr(C, u8)]`, or `#[repr(transparent)]` attribute
        (preferring `#[repr(transparent)]` on single-field newtype wrappers like
        `CriticalMutex` or `AutounsignalEvent` so call-ABI representation also
        matches) rather than relying on unspecified `repr(Rust)` layout or using
        `#[allow(improper_ctypes_definitions)]` on FFI functions to suppress
        warnings, and must `zr::static_assert!` both `size_of` and `align_of`
        against C++. On the C++ side, replacing non-trivial fields (such as
        `fbl::RefPtr`) with `OpaqueStorage` inside a `public` struct gives it
        implicitly trivial default/copy/move constructors and destructor
        (risking uninitialized storage or shallow-copying an owned Rust
        `RefPtr`); hide `OpaqueStorage` privately or `= delete` copy/move
        operations and restrict construction.
    5.  **Pinning (`Pin`, `#[pin_data]`, `!Unpin`) Fidelity**:
        * Inside a `#[pin_data]` struct, never use an unannotated
          `PhantomData<PhantomPinned>` (which leaves the generated `Unpin` impl
          active) or a bare `#[pin] _pin: PhantomPinned` on types reachable from
          `extern "C"` signatures (which triggers `rustc`'s `improper_ctypes`
          lint); use `#[pin] _pin: PhantomData<PhantomPinned>` (or another
          FFI-safe `#[pin]` field that is `!Unpin`), and remove redundant
          `PhantomData<PhantomPinned>` marker fields once the struct already has
          other `#[pin]` fields that make it `!Unpin`. Also verify that structs
          mirroring address-sensitive C++ `DISALLOW_COPY_ASSIGN_AND_MOVE` types
          whose fields are otherwise `Unpin` (e.g., `AtomicPtr<T>`) still opt
          into `#[pin_data]` + `!Unpin` and are marked `#[pin]` in parents.
        * When a `!Unpin` / `#[pin_data]` type is pin-initialized in place
          inside a `kalloc::Box`, `MaybeUninit` slot, or C++ `OpaqueStorage` FFI
          initializer (taking `*mut MaybeUninit<T>` or `&mut MaybeUninit<T>`),
          retain `Pin<kalloc::Box<T>>` and use public `pin_init` APIs
          (`Box::try_pin_init(...)`, `MaybeUninit::write_pin_init(...)`) rather
          than stripping `Pin` into a plain `kalloc::Box<T>` or calling
          `#[doc(hidden)]` `__pinned_init` manually.
        * When interior mutability (`OpaqueBytes`, `UnsafeCell`, atomics) allows
          relaxing a method on an address-sensitive or intrusive type from
          `Pin<&mut Self>` to a shared reference, keep the receiver as `self:
          Pin<&Self>` rather than `&self`.
    6.  **Strict C++ `private:` Visibility Parity**: C++ `private:` methods and
        constructors whose only Rust callers are `rust_*` FFI trampolines in the
        same `.rs` file must remain private (`fn`), not `pub(crate)` or `pub`.
* **C++ Inheritance & Class Naming**:
    1.  When porting a C++ derived class (e.g., `Derived : public Base`), do not
        flatten/inline the shared base class into the derived struct; convert
        the C++ inheritance style into a Rust trait and/or composed member to
        preserve the original intent.
    2.  When a C++ class delegates its implementation over FFI to Rust, keep the
        original C++ class name (e.g., `class RunQueue`) rather than renaming it
        to `RustFoo` (`RustRunQueue`), which implies two separate types.
    3.  Conversely, when a Rust shim/facade wraps an unported C++ concrete class
        (e.g., `VmSlotPageStorage`, `VmLz4Compressor`), name the Rust struct
        after the C++ class directly rather than `CppFoo` plus a `pub type Foo =
        CppFoo` alias.
* **No Manual Duplication of SDK, Arch, or Shared Kernel Definitions & Proper
  `bindgen` Usage**:
    1.  Do not manually redeclare constants, bitflags, structs, register/MMU
        definitions, or `.S` assembly entry points from `sdk/lib/...`,
        `zircon/system/public/...` (e.g., `zbi-format`), or shared internal
        kernel/arch headers (e.g., `<arch/x86/mmu.h>`,
        `<page_tables/x86/constants.h>`, `secondary.S` paddr helpers,
        `exceptions.S` handlers, or `arch_rs` `xgetbv`/`xsetbv`/`x86_cpu_ibpb`)
        inside callers or `*_ffi.rs` files; use existing crates in
        `sdk/lib/rust`, or bind and re-export them from the owning `arch_rs` or
        subsystem library so shared definitions stay single-sourced.
    2.  When `bindgen` is used, ensure it follows standard Fuchsia bindgen
        workflows rather than ad-hoc checked-in copies paired with
        `LINT.IfChange` / `LINT.ThenChange` comments against C headers.
    3.  Do not place Rust constant or type definitions in `raw_lines` inside
        `kernel_bindgen_crate` (`BUILD.gn`); define them in a `.rs` module file.
    4.  Define object sizes and offsets in `object-constants.h` symbolically
        relative to base constants (e.g., `kBaseOffset + kBaseSize`) rather than
        hardcoded magic numbers.
* **Algorithmic Complexity Parity & Idiomatic Rust Signatures**:
    1.  Verify that container and data-structure operations (such as intrusive
        list `splice`, `size`/`len`, or tree traversals) do not degrade an
        $O(1)$ C++ operation into an $O(N)$ traversal in Rust.
    2.  When a C++ pointer parameter cannot be `nullptr` (unconditionally
        dereferenced or `DEBUG_ASSERT`ed non-null), the Rust signature should
        take `&T` / `&mut T` rather than `Option<&T>`.
    3.  Flag newly added methods on a type that duplicate the exact type
        signature and semantics of an existing accessor on that type (including
        methods already exposed via `Deref<Target = Base>`).
    4.  Prefer existing in-tree utilities (`zr::slice_from_raw_parts` /
        `zr::slice_from_raw_parts_mut` for C/FFI `(ptr, len)` pairs where `ptr`
        may be null when `len == 0`, `zr::defer`, `zr::InlineFn` /
        `zr::SendInlineFnMut`, `Box::try_pin_init`, `write_pin_init`,
        `pin_init::pin_init_array_from_fn`, `fbl::Vector::truncate`,
        `fbl::StringBuffer`, `&CStr` with `{:s}` in `kprint!`,
        `DurationMono::from_seconds(1).into_nanos()`, and
        `UnsafeCell::get_mut()` when holding `Pin<&mut Self>`) over
        `core::slice::from_raw_parts[_mut]` on potentially null empty pointers,
        hand-rolled `Drop` cleanup structs, bespoke `(func, ctx)` closure
        erasure structs and `extern "C"` trampolines, hand-rolled `unsafe`
        closures, custom buffer types, magic numbers (`1_000_000_000`), or raw
        pointer dereferences in `Drop`.
    5.  **No New Kernel `libc` C Wrappers & `snprintf` Length Hygiene**: Never
        add new Rust FFI shims around legacy kernel `libc` C functions (e.g.,
        `rand()`/`srand()` in `zircon/kernel/lib/libc/src/`); use native in-tree
        Rust crates and kernel facilities instead (e.g., `rand::rngs::SmallRng`
        seeded via `global_prng::draw`). When C++ formats a stack buffer via
        `snprintf(buf, sizeof(buf), ...)` for a Rust FFI function taking `(const
        char*, size_t)` that truncates to `ZX_MAX_NAME_LEN - 1`, pass
        `strlen(buf)` rather than manually clamping `snprintf`'s `int` return
        value.
    6.  **Uninitialized Out-Buffers & Signed C Return Casts**: Take `&mut
        [MaybeUninit<u8>]` rather than `&mut [u8]` for destination/output byte
        buffers (e.g., compression, decompression, or VMO/crashlog reads) so
        callers do not have to zero-initialize buffers up front. Never cast
        signed C/FFI return values (`c_int` / `ssize_t`, e.g., `FILE::write`)
        directly `as usize` without clamping or checking `< 0` (e.g., `max(res,
        0) as usize`), which sign-extends negative errors into huge unsigned
        counts.
* **Behavioral, Debug-Switch, Branch-Hint, & Control-Flow Parity**:
    1.  **Branch Hints, `#[inline]`, & `#[must_use]` Parity**: Preserve C++
        `unlikely(...)` and `likely(...)` branch hints using
        `core::hint::cold_path()` (in the corresponding cold branch) in Rust.
        Add `#[inline]` to trivial accessors or hot-path methods to match C++
        `inline` definitions or sibling Rust methods, and annotate Rust types or
        functions with `#[must_use]` (or `#[must_use = "..."]`) when they
        represent saved state, guards, or results that must not be silently
        dropped (e.g., saved interrupt state, try-acquire results), matching C++
        `[[nodiscard]]` or `__WARN_UNUSED_RESULT`.
    2.  **`ASSERT` vs. `DEBUG_ASSERT` & Fail-Fast Parity**: Flag unintended
        upgrades of `DEBUG_ASSERT` to `ASSERT` or `debug_assert!` to `assert!`
        (especially when `assert!` calls an FFI function like `ints_disabled()`
        in a hot path), flag replacing a C++ release-build silent return on null
        (`DEBUG_ASSERT(p); if (!p) return;`) with an unconditional `.unwrap()`,
        and conversely flag unintended *downgrades* of C++ release-build panics
        to `.ok()` + `debug_assert!` or moving top-of-function single-init
        `ASSERT(!instance_)` checks after side-effecting mutations. When a safe
        Rust function adds a non-debug `assert!` or saturating `c_int::try_from`
        check absent from C++ because safe callers could pass arbitrary slice
        lengths into an `unsafe` C call, require a comment explaining why
        soundness requires it.
    3.  **Compile-Time Debug, Feature Gates, & Trace Macros (`LK_DEBUGLEVEL`,
        `ZX_DEBUG_ASSERT_IMPLEMENTED`, Sanitizers)**: Do not hardcode C++
        `LK_DEBUGLEVEL` checks (e.g., `WAIT_QUEUE_VALIDATION`) to `false` in
        Rust; wire them to `cfg!(...)`. Verify `#[cfg(...)]` and `BUILD.gn`
        gates (such as KASAN/sanitizer or `kernel_no_userabi` configs) match C++
        build conditions rather than compiling out needed modules, and ensure
        cross-language conditional compilation matches across FFI boundaries
        (e.g., if Rust FFI declarations or exports are gated by
        `#[cfg(target_arch = "x86_64")]`, the corresponding C++ declarations and
        `#include`s in `*_ffi.{cc,h}` must be guarded by `#if ARCH_X86`). For
        trace macros and conditionally compiled logging (e.g.,
        `oom_ktrace_duration!`), verify the exact C++ release-build expansion so
        C++ macros that unconditionally emit runtime traces in certain
        configurations despite their arguments are not inadvertently compiled
        out in Rust by overly strict `cfg!(...)` gates. In C++ headers using
        `<zircon/assert.h>`, use `#if ZX_DEBUG_ASSERT_IMPLEMENTED` consistently.
    4.  **Control-Flow, Panic Formatting, & Helper Parity**: Keep function
        boundaries and control flow aligned with C++ (avoid inventing extra
        helper functions like `flush_range` or manual `if cond { #[cold]
        #[inline(never)] fn panic_*() -> ! { panic!(...) } }` invariant wrappers
        when inline code, `panic!`, or Zircon's `assert!`—which already emits
        its `__assert_failed` panic path cold and out-of-line—suffices, and flag
        edits to existing functions outside the scope of the port). Use existing
        string-formatting helpers (e.g., `page_state_to_string(state)`) instead
        of `{:?}` (`Debug`) when matching C++ panic/log messages, and omit
        trailing `\n` in Rust `panic!` messages.

    5.  **Hardware Wait & Mitigation Ordering**: When porting sensitive hardware
        synchronization, CPU vulnerability mitigations (e.g., RSB stuffing via
        `x86_ras_fill`), or idle wait sequences (e.g., `MONITOR`/`MWAIT`),
        strictly preserve the exact statement ordering of the C++ original. Do
        not hoist function calls, global memory loads, timestamp sampling, or
        tracing scopes into an armed hardware wait window, and do not place them
        between a mitigation macro/call and the sensitive instruction it
        protects.
* **Orphaned Cross-Language FFI, C++ Header, `BUILD.gn`, & Doc Dead-Code
  Audit**: Audit both the ported module and any collaborating modules for code
  or doc links made dead by the port, **without deleting cohesive, tested
  general-purpose APIs from shared foundational library crates** (`fbl`, `zr`,
  `ksync`, `sync`, etc., such as `WavlTree` traversal methods and their unit
  tests) merely because one downstream subsystem stopped calling them (dead-code
  pruning applies to transitional FFI shims, C++ facade overloads, and
  subsystem-internal helpers):
    1.  **Dead C++ Methods, FFI Shims, Orphaned Comments, &
        `#![allow(dead_code)]` Helpers**: Omit `pub` on `#[unsafe(no_mangle)]`
        `rust_*` FFI entry points (`#[unsafe(no_mangle)]` already exports the
        symbol at link time for C++, while `pub` pollutes `pub mod` Rust APIs
        and inline `mod tests` can access private items via `use super::*`).
        Remove C++ declarations, dead C++ overloads, lockdep tokens, uncalled
        C++ `AssertLayout()` helpers, `.cc` forwarding shims, orphaned Doxygen
        or block comments left behind when their corresponding C++ function or
        struct is deleted/moved, `rust_*` / `cpp_*` FFI entry points, duplicate
        `zr::static_assert!` size/align checks across files, unused
        `#[derive(Default)]` attributes, unused linker `static`s, and unused
        Rust methods (including dead helpers masked by crate-level
        `#![allow(dead_code)]`) that have no remaining callers once callers move
        to Rust; tighten remaining Rust functions' visibility (`fn` or
        `pub(super)`) and gate helpers/statics whose only remaining callers are
        unit tests or non-x64 FFI behind `#[cfg(ktest)]` or matching
        `#[cfg(target_arch = ...)]` (guarding non-arch C++ FFI headers/GN
        sources with `#ifndef ARCH_...` and `if (current_cpu != ...)`).
    2.  **Orphaned FFI-Only Parameters & Conversion Helpers**: Remove Rust
        helpers or parameters that only existed to serve removed C++ FFI callers
        (e.g., C++-supplied `now` timestamps on `*_with_ticks` wrappers, unused
        `as_raw` / `from_raw` methods, or unused parameters on manual
        `rust_*_init` functions).
    3.  **Layout-Only C++ Types & `OpaqueStorage`**: When C++ no longer
        constructs, embeds, or takes `sizeof(T)` of a ported type (only passing
        `T&` / `T*`) or no longer uses an auxiliary struct/enum across FFI
        (`Stats`, `State`, `StateLayout`, `OpaqueStorage` fields), remove the
        C++ definitions, `bindgen` allowlist entries, and `zr::static_assert!`
        checks that kept them alive solely for layout assertions.
    4.  **Empty `*_ffi.h` Headers, Unused `#include`s/`deps`, & Stale `bindgen`
        Rules**: Delete emptied `*_ffi.h` headers, remove unused `#include`s
        (including unused umbrella `#include`s in shared `test_helper.h`
        headers) and forward declarations from modified `.h`/`.cc` files, prune
        unused C++ `deps` and stale single-file `source_set`s in `BUILD.gn` once
        `.cc` includes are removed, migrate `BUILD.gn` `deps` from C++
        `source_set`/`:headers` targets to `-rs`/`_rs` Rust targets when callers
        move to Rust (e.g., `"//src/lib/lazy_init:lazy_init_rs"` rather than
        `"//src/lib/lazy_init"`), and omit disallowed `output_name`/`edition`
        args, redundant `function_allowlist = []`, or unreachable
        `type_blocklist` entries (under `--no-recursive-allowlist` +
        `opaque_types`) in `kernel_bindgen_crate` (`BUILD.gn`).
    5.  **Documentation Link & Identifier Hygiene (`doc_checker`, `*.md`)**:
        When `.cc`/`.h`/`.rs` files are deleted, moved, or ported, or when type
        names are changed, search `docs/` and in-tree Markdown files (including
        `README.md`, `DESIGN.md`, and `.agents/` skill/agent docs) for stale
        type names, code examples, links to the deleted/moved file paths, or
        line anchors (e.g., `/zircon/kernel/.../foo.cc#28`) and update the
        surrounding documentation prose so `doc_checker` does not fail in CQ and
        documentation remains accurate.

### 4. Fuchsia Review (`Model: "inherit"`)

Run Step 4 as **two parallel `Model: "inherit"` subagents** so the upstream
Fuchsia `/review` pipeline runs at full multi-agent fidelity without competing
for context with the Zircon-specific checklist:

#### 4a. Upstream Fuchsia `/review` Pipeline (`Model: "inherit"`)

Spawn a dedicated `Model: "inherit"` subagent (passing `<fuchsia_repo_root>`,
the owning repository root, its VCS (`git` or `jj`), `--project` (`fuchsia` or
`vendor/google`), the resolved immutable commit hash, the commit message, and
the changed file list from Step 0) whose **sole job** is to execute the in-tree
Fuchsia review skill end-to-end with these `kernel-review` overrides:

* **Explicit Skill & Effort Mode**:
    * Read and follow `<fuchsia_repo_root>/.agents/skills/review/SKILL.md`
      end-to-end (do **not** load any other top-level `review` skill outside
      this checkout or bypass it by cherry-picking domain skills manually).
    * Run in **`deep`** mode by default unless the user explicitly requested
      `standard` mode.
* **Pin Worktree, Script Paths, & Commit Hash**:
    * Invoke both helper scripts via `<fuchsia_repo_root>`-qualified paths so
      multi-worktree sessions never run a stale script or read configs from
      another checkout:
        * `<fuchsia_repo_root>/.agents/skills/review/scripts/resolve_skills.py`
          with explicit `--repo_root=<fuchsia_repo_root>` and `--project`.
        * `<fuchsia_repo_root>/.agents/skills/review/scripts/render_report.py`
          with explicit `--workspace=<fuchsia_repo_root>`.
    * Pass the owning repository root, its VCS (`git` or `jj`), and the resolved
      immutable commit hash (not a symbolic ref) to every nested subagent so all
      VCS commands and finding `revision` fields target the exact worktree and
      commit.
* **Mandatory Multi-Agent Execution (No Single-Agent Shortcut)**:
    * Whenever `define_subagent` and `invoke_subagent` are available in your
      toolset, follow the multi-agent execution path in the selected mode skill.
      Do **not** take its sequential single-agent fallback to save latency,
      reduce turns, or because the diff appears small; use that fallback only
      when subagent tools are absent.
* **Output Handoff Contract (Replacing Interactive User Output)**:
    * Complete Step 5 of `.agents/skills/review/SKILL.md` using
      `<fuchsia_repo_root>/.agents/skills/review/scripts/render_report.py` with
      `--workspace=<fuchsia_repo_root>` (fixing any JSON validation errors until
      it exits 0).
    * Instead of printing the Markdown to a user and stopping:
        1.  Write the rendered Markdown verbatim to `<Artifact Directory
            Path>/step4a_fuchsia_review.md` (`UserFacing: true`).
        2.  Copy the validated `review.json` to `<Artifact Directory
            Path>/scratch/step4a_review.json`.
        3.  Return to the parent via `send_message`: the decision, blocking and
            suggestion counts, Round-1 `agent_skills` invoked, challenger stats
            (`challenger_kept` / `challenger_total`, when Round 2 ran), both
            output paths (`step4a_fuchsia_review.md` and
            `scratch/step4a_review.json`), and a concise summary of surviving
            findings with file/line anchors.
* **Parent Compliance Check**: When Step 4a finishes, verify that
  `scratch/step4a_review.json` was validated by `render_report.py` and that
  nested Round-1 reviewers actually ran (whenever `retained_files` was
  non-empty). If Step 4a fell back to a single-agent self-review despite
  subagent tools being available, note the degraded coverage explicitly (or
  re-dispatch Step 4a).

#### 4b. Zircon Kernel Review Checklist (`Model: "inherit"`)

In parallel with Step 4a, spawn a separate `Model: "inherit"` subagent (passing
the Step 0 context and changed file list) to evaluate the Zircon-specific checks
below and write its report directly to `<Artifact Directory
Path>/step4b_zircon_checklist.md` (`UserFacing: true`). Step 4b does **not**
need to re-run `.agents/skills/review/SKILL.md` (Step 4a handles that); focus
solely on verifying these items against the diff and surrounding code:

* **Bug-Fix Regression Tests & Kernel Test Hygiene**:
    * If the commit is a bug fix or behavioral change (rather than a pure
      refactoring/porting change) and does not include a new or updated test,
      check whether a userspace core test (`//zircon/system/utest/core/...`) or
      kernel unit test (`#[unittest::test]`) can be written to demonstrate the
      fix or behavior change.
    * In kernel unit tests (`#[test]` / `#[unittest::test]`), prefer test
      harness macros (`unittest::assert_*`, `expect_*`, `unwrap_ok!`) over
      `core::assert!` or `.unwrap()` which panic the kernel; inside IRQ-disabled
      or spinlock critical sections, **must** use non-short-circuiting
      `expect_true!`, `expect_eq!`, etc., rather than `assert_*`, so a failure
      does not early-return while holding a spinlock or leaving interrupts
      disabled.
    * When adding tests for generic or multi-variant primitives (e.g., locks
      with and without Priority Inheritance, or multiple hardware variants),
      verify that test assertions and coverage are symmetric across all
      variants, and do not silently swallow fallible operations with `let _ =
      ...` (prefer `.unwrap()` / `.expect(...)` in tests).
* **Cold-Path Hint Placement Analysis (`core::hint::cold_path()`)**:
  Independently of C++ parity, analyze conditional branches across added or
  modified Rust functions to identify rare, slow-path, fallback, error/abort,
  contention, or diagnostic/logging branches inside hot or inline functions
  where calling `core::hint::cold_path()` would improve branch layout and keep
  fast-path code generation compact.
* **Hard Ban on `core::hint::spin_loop()`**: Treat any use of
  `core::hint::spin_loop()` or `std::hint::spin_loop()` in kernel or shared
  Zircon Rust code as a blocking issue (it is broken on arm64 emulators);
  require `arch_rs::r#yield()` in kernel code (`libarch::r#yield()` in
  host/shared builds).
* **Macro, Bitfield, Boot-Static, & Closure Hygiene**:
    * **Macro Hygiene (`$crate::` & `cfg_select!`)**: Ensure types and traits
      referenced inside `macro_rules!` expansions are fully qualified with
      `$crate::` (e.g., `$crate::LockPolicy`) so callers in other modules do not
      need imports, and verify `cfg_select!` macro invocations handle all target
      architectures (`x86_64`, `aarch64`, `riscv64`).
    * **Bitfield & Packed Representation Limits**: Verify that maximum values
      for bitfields, packed representations, or shifting bounds do not overflow
      into reserved indices (e.g., index 0), and require compile-time assertions
      (`zr::static_assert!`) to validate packed representation limits.
    * **Early-Boot Statics, DRY Helpers, & Closure Idioms**: Prefer
      `LazyInit<..., lazy_init::NoCheck>` for static variables initialized
      unconditionally during early boot phases (e.g., `LK_INIT_LEVEL_EARLIEST`),
      factor duplicated pointer-provenance extraction or lock-acquisition logic
      across methods/FFI trampolines into shared helpers, and omit unnecessary
      `return` keywords in closure bodies.
* **Scope Discipline & Avoiding Transitional Churn**: Flag unrelated subsystem
  changes or secondary optimizations bundled into a port or delicate
  lock-free/concurrency CL so they can be split into separate CLs, and question
  churning transitional single-TU C++ headers or FFI shims that will soon be
  deleted altogether when ongoing porting finishes.
* **Cross-Cutting FFI, API, and Comment Hygiene** (especially when Step 3 was
  skipped, e.g. on FFI-pruning or standalone Rust/C++ CLs):
    * FFI shims/facades live in the owning callee subsystem crate (never a
      caller module), already-ported Rust functions are called directly rather
      than via `extern "C"`, FFI boundary files use underscores
      (`foo_ffi.{cc,h,rs}`), `*_ffi.rs` files only proxy C++ <-> Rust without
      defining domain types/methods, and callers invoke methods on Rust types
      rather than raw `bindings::cpp_*` calls.
    * Public C++ `OpaqueStorage` wrappers do not expose trivial copy/uninit
      constructors over owned Rust state (`RefPtr`) or suppress warnings via
      `#[allow(improper_ctypes_definitions)]`, `fbl::RefPtr` -> `&T` FFI
      forwarding preserves null handling or `DEBUG_ASSERT(ptr)`, and mutating
      C++ `extern "C"` declarations take non-`const` `T*`.
    * No `pub` on `#[unsafe(no_mangle)]` `rust_*` FFI entry points, orphaned C++
      methods/overloads/lockdep tokens/`AssertLayout()`, orphaned Doxygen/block
      comments left above unrelated declarations, `rust_*`/`cpp_*` FFI shims,
      `as_raw`/`from_raw` helpers, `#![allow(dead_code)]`-masked dead methods,
      unused `#[derive(Default)]`/linker statics/duplicate `zr::static_assert!`s
      (gate test-only/arch-only helpers behind `#[cfg(ktest)]` or
      `#[cfg(target_arch = ...)]`, without deleting cohesive general-purpose
      APIs from shared library crates like `fbl`/`zr`/`ksync`), layout-only C++
      structs/enums (`OpaqueStorage`/`StateLayout` when C++ only uses
      `T&`/`T*`), empty `*_ffi.h` headers, unused `#include`s (including
      umbrella `test_helper.h` headers)/forward declarations, unused C++
      `BUILD.gn` `deps`/stale `source_set`s or C++ `:headers` groups where a
      Rust `-rs`/`_rs` target is needed, disallowed `kernel_bindgen_crate` args
      (`output_name`, `edition`) or redundant allowlists/blocklists, or
      broken/stale `docs/`, `README.md`, `DESIGN.md`, or `.agents/` Markdown
      links and architectural type lists (`doc_checker`).
    * No manual duplication of `sdk/lib/...`, `zircon/system/public/...`, or
      shared internal kernel/arch header/assembly definitions (bind/re-export
      from the owning `arch_rs` or subsystem crate), no new Rust FFI wrappers
      around legacy kernel `libc` C functions (e.g., `rand()`), no misuse of
      `bindgen` with `LINT.IfChange`, and no Rust definitions inside `bindgen`
      `raw_lines`.
    * Proper `Pin` / `#[pin_data]` hygiene (`#[pin] _pin:
      PhantomData<PhantomPinned>` rather than unpinned
      `PhantomData<PhantomPinned>` or FFI-unsafe bare `PhantomPinned`, no
      redundant `PhantomData<PhantomPinned>` when other `#[pin]` fields already
      make the struct `!Unpin`, `!Unpin` on `AtomicPtr`-backed address-sensitive
      wrappers, `Pin<kalloc::Box<T>>` via `Box::try_pin_init` or
      `MaybeUninit::write_pin_init` rather than `__pinned_init`, and `self:
      Pin<&Self>` on shared methods of pinned types).
    * Preserve non-obvious inline "why" comments from deleted `*_ffi.{cc,rs}`
      files when inlining calls into callers; check for broken relative comments
      (e.g., `"See WARNING above"` after header pruning), stale
      identifier/parameter names or C++ `|var|` pipe syntax in moved comments
      (and use existing C++ names when referencing not-yet-ported methods),
      missing `TODO(https://fxbug.dev/...):` prefixes on temporary shims,
      degraded $O(N)$ container operations, `Option<&T>` parameters where `None`
      is invalid, duplicate accessors (including `Deref` duplicates), or verbose
      repeated module paths where a `use` import suffices.

### 5. Performance and Code Generation (`Model: "flash"` for disassembly collection -> `Model: "inherit"` for analysis)

Determine the requested performance analysis level (`none`, `brief`, or
`thorough`):

* **None** (default if not requested): Skip this step.
* **Brief** (when the user requests a "brief" performance analysis, or requests
  a performance analysis without specifying "thorough"):
    * **Reuse the existing build configuration** (from Step 2, or the current
      build directory if Step 2 was skipped). Do **not** run `fx set`, change
      build arguments, or compile additional architectures.
    * **At most one additional incremental build (baseline without the CL):**
        1.  First, using the output from Step 2 (`HEAD`)—or building only the
            specific affected target(s) at `HEAD` if Step 2 was
            skipped—disassemble **only** the specific modified or added
            functions (`llvm-objdump --disassemble-symbols=<sym>`).
        2.  If a before/after comparison is applicable (e.g. modifying existing
            functions or converting C++ -> Rust), you may temporarily checkout
            `HEAD~1`, perform **one** incremental build of only the specific
            affected target(s), extract the disassembly for the baseline
            symbols, and immediately restore `HEAD`. (Ensure no other steps or
            subagents are concurrently reading the working tree while `HEAD~1`
            is checked out.)
    * **No experimental edits or rebuilds:** Do **not** modify code or data
      structures to test potential optimizations; recommend improvements based
      on your analysis of the source and disassembly.
* **Thorough** (only when the user explicitly requests a "thorough" performance
  analysis):
    * Analyze both x86 and arm objdumps for this change (building both
      architectures if not already built).
    * If the change is meant to be behavior-preserving (for example if it's a
      C++ -> Rust conversion) then evaluate for performance parity against the
      baseline.
    * If introducing new logic and behaviors, check if the code generation is
      obviously 'bad' and if there are minor code / data changes that could
      improve it, testing candidate changes if needed.

**Kernel-Only Builds for Disassembly:**

When disassembling `//zircon/kernel` code (at `HEAD` if Step 2 was skipped, at
`HEAD~1` for a baseline comparison, or across architectures / candidate changes
in `thorough` mode), you **only** need to build the kernel ELF binary rather
than running a full `fx build` (which unnecessarily compiles userspace packages,
ZBIs, and Bazel product bundles):

```bash
fx [--dir=<build_dir>] build kernel_<arch>.<switchset>[-<variant>]/<kernel_target>
```

For example, `fx --dir=out/arm build
kernel_arm64.lk_debug_level_2/vmzircon.with-tests` or `fx build
kernel_x64.lk_debug_level_0/vmzircon`. Choose each component to match the build
directory and analysis goal:

* **Build directory (`--dir=<build_dir>`)**: Omit to use the current default
  `fx` build directory, or pass `--dir=<build_dir>` when targeting a specific or
  per-architecture build directory (e.g., `out/arm`, `out/x64`).
* **Architecture (`<arch>`)**: `x64`, `arm64`, or `riscv64`, matching the target
  architecture configured in `<build_dir>`.
* **Debug level / switchset (`<switchset>`)**: Reuse the `kernel_*` toolchain
  directory already populated in `<build_dir>` (when Step 2 has run) and keep it
  identical between `HEAD` and `HEAD~1`. Common switchsets are
  `lk_debug_level_2` (`LK_DEBUGLEVEL=2`, debug assertions enabled, standard for
  `eng`) and `lk_debug_level_0` (`LK_DEBUGLEVEL=0`, debug assertions disabled as
  in `user` / `userdebug`, useful when `DEBUG_ASSERT` / `debug_assert!` checks
  obscure hot-path codegen), plus any active toolchain variant suffix (e.g.,
  `-kasan`). In `thorough` mode (or when a large dispatcher's only other callers
  are `#[cfg(ktest)]` unit tests), inspect `lk_debug_level_0/vmzircon` as well:
  when `#[cfg(ktest)]` callers are compiled out, ThinLTO can inline a
  multi-kilobyte single-caller handler (e.g., `vmexit_handler`) into a
  thread-blocking loop and pin every cold arm's stack spills across
  `block`/`HLT` unless marked `#[inline(never)]`. Never use `static-checks`
  (`kernel_<arch>.static-checks`), which compiles unoptimized
  (`optimization_mode = "none"`) for static lints only.
* **Kernel binary (`<kernel_target>`)**: Use `vmzircon.with-tests` when unit
  tests are enabled in the switchset (such as `lk_debug_level_2`, matching `eng`
  builds and required when disassembling test symbols), or `vmzircon` for a
  standalone kernel without built-in unit tests (faster to link when test
  symbols are not needed, and required when unit tests are disabled such as in
  `lk_debug_level_0`). The build writes the unstripped ELF directly to that same
  `<build_dir>/kernel_<arch>.<switchset>[-<variant>]/<kernel_target>` path for
  `llvm-objdump`.

**Two-Phase Execution for Step 5:**

1.  **Phase A — Disassembly Collection (`Model: "flash"`)**: Use a `flash`
    subagent (run after Step 2 completes) to locate (or minimally build, using
    the kernel-only target above for `//zircon/kernel` changes) the compiled
    binary/object files, resolve mangled symbol names for the modified/added
    functions, run `llvm-objdump --disassemble-symbols=<sym>` at `HEAD` (and
    `HEAD~1` if applicable, restoring `HEAD` immediately), run `fx bazel
    shutdown` when all builds are finished, and write the extracted disassembly
    to scratch files in `<Artifact Directory Path>/scratch/`.
2.  **Phase B — Assembly & Stack Analysis (`Model: "inherit"`)**: Using the
    `pro` model (either directly in the orchestrator or via a `Model: "inherit"`
    subagent in a single pass over the scratch disassembly files and source
    diff), evaluate the disassembly and prepare a report on any issues and
    potential improvements that could be made. Explicitly check for and
    consider:
    * **Unnecessary or excessive stack usage & SafeStack spills**: Watch for
      large stack frames or avoidable stack allocations/copies in kernel code:
        * **Address-taking assertions on hot paths (`lk_debug_level_2`)**:
          Prefer `debug_assert!(a != b)` / `debug_assert!(a == b)` over
          `debug_assert_ne!` / `debug_assert_eq!` on hot paths (context
          switches, page faults, lock operations, VM exits); the `_*_ne!` /
          `_*_eq!` macros expand to `assert_failed(&a, &b, ...)` and force
          stack/SafeStack address-taking spills that grow frames and inhibit
          ThinLTO inlining.
        * **`&SmallStruct` SafeStack entry spills**: Pass small `Copy` structs
          or scalar fields by value rather than `&Struct` to out-of-line helpers
          called from hot entry paths so the caller does not unconditionally
          spill the struct onto SafeStack just to pass its address.
        * **SafeStack tail-call inhibition**: Watch for inlining a helper with a
          large stack/SafeStack buffer (e.g., `BatchPQRemove`) into a wrapper
          that otherwise tail-calls a slow path with its own buffer: on x86_64
          (`-fsanitize=safe-stack`), any local SafeStack allocation prevents
          tail-call optimization and stacks both frames together.
    * **Cold-path outlining (`core::hint::cold_path()` & cold `dprintf!`)**:
      Check whether rare, fallback, or diagnostic branches inlined into hot
      paths need `core::hint::cold_path()` to move cold code out of the hot
      instruction stream. Inside hot loops and dispatchers, outline cold
      multi-argument `dprintf!` / `kprintln!` diagnostic blocks into `#[cold]
      #[inline(never)]` helpers taking scalar arguments so
      `[core::fmt::rt::Argument; N]` buffers are not allocated in the hot
      function's SafeStack prologue.

    * **Struct hot-field ordering (`disp8` vs. `disp32`), cross-language `asm!`
      inlining, & duplicate TLS/constant checks**:
        * On performance-critical structs containing large aligned
          arrays/buffers (e.g., `>= 128 B`), check whether `repr(Rust)` places
          the large buffer at offset `0` and pushes hot scalar/pointer/atomic
          fields past `+0x7f` (`disp32` on x86_64); use `#[repr(C)]` with hot
          fields first (`+0x00..+0x7f`, `disp8`) and large cold buffers last.
        * On tiny hot-path `#[unsafe(no_mangle)] extern "C" fn` FFI shims
          wrapping inline `asm!`, add `#[inline]` (with
          `#[expect(unused_attributes)]` if needed) so cross-language ThinLTO
          emits `inlinehint` and inlines them into C++ callers.
        * Avoid re-fetching `thread::current_get()` (and repeating `l2`
          null/alignment `ub_check`s) across helper calls when `t` was already
          fetched, and precompute `const` `[u32; N]` arrays instead of calling
          `.as_chunks::<N>()` at runtime on constant byte slices.
    * **Rust raw-pointer dereference alignment checks in debug builds**: In
      Rust, dereferencing a raw pointer (`*ptr`, `&*ptr`, `&mut *ptr`,
      `(*ptr).field`, `NonNull::as_ref`, etc.) can, in debug builds (such as
      `lk_debug_level_2`), result in a runtime alignment test (and
      `panic_misaligned_pointer_dereference` branch) being emitted when the
      compiler cannot statically prove alignment. Explicitly check the
      disassembly and source for these alignment tests and, if possible,
      recommend restructuring the code to avoid them (e.g., by retaining or
      passing references where sound, or restructuring how pointers/references
      are derived and dereferenced so alignment is statically known).

### 6. Concurrency (`Model: "inherit"`)

If Step 0 determined that the code change or its surrounding context involves
concurrency, parallelism, locks, atomics, `UnsafeCell`, or data structures
shared across CPUs, perform this step; otherwise skip.

Spawn a `Model: "inherit"` subagent to examine the code change with an eye for
concurrency and parallelism. Items you are specifically evaluating:

* Use of locking is appropriate and minimal: avoid redundant lock acquisitions
  (e.g., when a wrapper function makes multiple calls that each acquire the same
  lock or duplicates bounds checks, consolidate them into a single inner call
  that holds the lock once) and avoid redundant atomic operations on
  known-contended lock paths (e.g., if a trylock or fast-path CAS just failed,
  call the contended slow-path directly rather than re-attempting a back-to-back
  CAS on a known-contended lock word).
* Lock scopes are not widened across operations (such as `thread.resume()`) that
  C++ performed outside the lock, atomic loads are not hoisted out of
  conditional branches, and redundant lock assertions (e.g.,
  `assert_lock_not_held` immediately after `assert_no_transaction_active`) are
  avoided.
* Runtime trace arguments (such as `PerCpu` or active transaction reads for
  `ktrace`) are evaluated lazily inside the trace macro rather than eagerly
  before checking whether the trace category is enabled.
* Never use `core::hint::spin_loop()` or `std::hint::spin_loop()` in spin-wait
  loops (broken on arm64 emulators); require `arch_rs::r#yield()` /
  `libarch::r#yield()`.
* 'manual' concurrency using `UnsafeCell` looks correct—in particular, when a
  `// SAFETY:` comment claims a global or field is written only during
  single-threaded early boot before secondary CPUs start, verify in the boot
  init call order that the write actually precedes `platform_init_smp()` / AP
  bringup (e.g., `x86_bringup_aps`).
* **Zero `Freeze` Bytes on Concurrent Self-Destructing Types & No Live `&Self`
  Across Blocking/Unlock**: No shared reference (`&Self`) or lifetime-unified
  lock guard remains in scope across a thread-blocking call (e.g.,
  `scheduler::block` / `block_etc_postamble`) or lock release after which
  another CPU/thread may destroy the object. Furthermore, on synchronization
  primitives (`Mutex`, `Event`, `Semaphore`, `WaitQueue`) where a non-blocking
  method taking `&self` (e.g., `release(&self)`, `signal(&self)`) performs an
  atomic state transition after which another CPU can immediately acquire,
  release, and destroy the object (`~T` / `Drop`, such as zeroing `fbl::Canary`
  magic) *before* `&self` returns, Stacked Borrows and Tree Borrows function
  protectors (`LLVM readonly`) make any bare `Freeze` field in `Self` immediate
  UB: verify **every** field mutated during init or destruction (`Canary` magic,
  lock-name/spin-tracing storage) is wrapped in `UnsafeCell` (zero `Freeze`
  bytes), and verify `PinnedDrop::drop(self: Pin<&mut Self>)` does not violate
  `# Safety` aliasing claims while background threads still hold `&Self`. For
  unlock methods taking `&self` on synchronization primitives (such as
  spinlocks), explicitly document in `# Safety` that the backing allocation must
  remain live until the call returns (so it cannot release a lock guarding its
  own container's destruction), or provide raw-pointer release helpers if
  callers require that pattern.
* Data structures that might be used concurrently across CPUs are structured to
  minimize false contention.
* Memory orders on atomic operations. If converting existing C++ memory orders
  should exactly match the C++. Any memory order that is not Sequentially
  Consistent should have a justification as to why this is not the case (note
  that single-init `swap(true, Ordering::Relaxed)` guards with no paired
  `Release` store should use `Relaxed` rather than `Acquire`).

Prepare a report on your findings.

### 7. Provenance (`Model: "inherit"`)

If Step 0 determined that the change is manipulating raw pointers, storing
tagged pointers in integer/atomic words, notionally running some kind of
allocator, projecting pinned structs alongside callback/raw pointers,
implementing/deriving `Recyclable`/`UniquePtr`/`RefPtr` lifecycle hooks,
wrapping zero-sized `OpaqueFacade` types, exposing `&'static T` boot globals, or
holding references across blocking/rescheduling/VM-exit calls and hence might
need to be examined for provenance, continue; otherwise skip.

Spawn a `Model: "inherit"` subagent to perform a careful analysis of the changed
code and existing code against the rules of Rust provenance and prepare a
thorough report, specifically checking:

* **No Read-Only Reference Round-Trips or Zero-Sized `&OpaqueFacade`
  Coercions**: Never convert a `NonNull<T>` or `*mut T` into a shared reference
  `&T` and then cast back to `*const T` / `*mut T` (e.g.,
  `core::ptr::from_ref(x.foo()).cast_mut()`) when the stored pointer can be
  returned directly via `.as_ptr()`. In particular, never auto-dereference
  `Pin<UniquePtr<Facade>>` or `RefPtr<Facade>` wrapping a 0-byte
  `fbl::OpaqueFacade` (`size_of == 0`) to `&Self` and cast
  `from_ref(self).cast_mut()`—that shrinks provenance to `[addr, addr)` (0
  bytes) before C++ accesses non-zero offsets or passes embedded Rust subobjects
  back to Rust under ThinLTO; extract raw pointers directly via
  `UniquePtr::as_ptr` / `RefPtr::as_ptr`.
* **Tagged-Pointer Atomics (`AtomicPtr<T>`) & Hardware Register Provenance
  Exposure**: When an atomic state or lock word packs a pointer alongside
  low-bit state flags (e.g., `Thread* | STATE_FLAG_CONTESTED`), type the field
  as `AtomicPtr<T>` (using `.map_addr(...)` to set or mask flags) or
  `zr::AtomicConstPtr<T>` rather than `AtomicUsize`, preserving Strict
  Provenance without needing `core::ptr::with_exposed_provenance`. Conversely,
  when writing a Rust pointer (such as `HOST_RSP` or `HOST_IDTR_BASE`) as an
  integer into a hardware/VMCS register from which the CPU or assembly later
  restores a register and accesses memory directly, use `.expose_provenance() as
  u64` rather than `.addr() as u64`.
* **Pointer Cast Hygiene**: Prefer `core::ptr::from_ref(x)` /
  `core::ptr::from_mut(x)` with `.cast::<T>()`, `.cast_const()`, `.cast_mut()`,
  `NonNull::from(&mut slot).cast()` (over `NonNull::new_unchecked`),
  `NonZero::new(addr).map(NonNull::with_exposed_provenance)` (for syscall-mapped
  addresses), and `MaybeUninit::as_mut_ptr()` over chained `as *const _ as *mut
  _` casts or `Box::as_ptr(&uninit_box).cast()`. When obtaining a mutable
  pointer to interior-mutable state from a shared reference (`&self`), call
  `.get()` directly on the inner `UnsafeCell` or `zr::OpaqueBytes` field rather
  than casting the outer `&self` via `self as *const _ as *mut _`.
* **No `&'static T` Materialization Before All Writes to a `Freeze` Global
  Complete**: Returning `&'static T` where `T: Freeze` (contains no
  `UnsafeCell`) promises LLVM and Stacked/Tree Borrows that all bytes of `T` are
  immutable for the entire `'static` lifetime—dropping a local binding does
  **not** end `'static`. Never call a helper that materializes `&'static T`
  during boot initialization if any field of that global is written afterward;
  populate a stack-local `T` and write the global once at the end of init, or
  return `Copy` values via `*STATIC.as_ptr()` / `&raw const`.
* **Complete `Pin::as_mut().project()` Writes Before Deriving Raw Callback
  Pointers**: Never derive a raw pointer for callbacks from `&pinned_box` before
  calling `pinned_box.as_mut().project()`—`project()` retags `Unpin` fields as
  `Unique` (`&mut`), invalidating pointers previously derived from `&Self`.
  Finish all `as_mut().project()` mutations first, then convert to `UniquePtr` /
  `Box` and obtain the raw pointer via `UniquePtr::as_ptr(&val)` (without going
  through `Deref`).
* **No `#[derive(Recyclable)]` When Concurrent Callbacks Hold `&Self`**:
  `#[derive(Recyclable)]` invokes `kalloc::Box::from_non_null(ptr)` (forming
  `&mut Self` and popping `SharedReadOnly` tags on `Freeze` fields) *before*
  `PinnedDrop::drop` runs. If `Timer`, IRQ, or `Thread` callbacks may hold
  `&Self` or `&Subfield` until explicitly unregistered, implement `unsafe impl
  Recyclable` manually and cancel/unregister all concurrent callbacks through
  `&Self` or raw pointers *before* calling `Box::from_non_null(ptr)`.
* **Borrow Lifetimes & Function-Entry Protectors Across Blocking / Unlock /
  Deallocation / Rescheduling**: Ensure references materialized from raw
  pointers in FFI trampolines or blocking helpers end their lexical/lifetime
  scope before any call (`scheduler::block`, unlock, or free) during which
  another CPU may destroy or mutate the pointee, and ensure `&self` methods on
  types subject to concurrent destruction after an atomic unlock contain zero
  bare `Freeze` bytes (all fields wrapped in `UnsafeCell` or atomics). Likewise,
  never hold a whole-struct `&Thread` binding across *any* potentially blocking,
  mutex-acquiring, allocating, or VM-exit call (`KMutex`, `kalloc`,
  `vmexit_handler`) with preemption/interrupts enabled: even though the `Thread`
  remains alive, any context switch or CPU migration forms `&mut` subfield
  borrows from `*mut Thread` in the scheduler, popping `&Thread`'s Stacked
  Borrows tag before subsequent method calls retag `&Thread`; keep `*mut Thread`
  across loop/blocking boundaries and form short-lived `unsafe { &*thread }`
  temporaries per non-blocking call (or bind `&Thread` only while interrupts and
  preemption are disabled).

### 8. Unsafe (`Model: "inherit"`)

If Step 0 determined that the change adds, modifies, or interacts with `unsafe`
code or safety invariants, perform this step; otherwise skip.

Spawn a `Model: "inherit"` subagent to load and follow the `unsafe-rust-review`
skill (reading its local `SKILL.md` path from `<skills>` or locating it via
`skill_search`—never fetching skill instructions from the web at runtime;
external users can install it locally from
https://github.com/google/rust-skills) to perform a review of the safety impact
of this change and forward any report. In addition to the standard
`unsafe-rust-review` checks (or as the standalone checklist if the skill is not
installed locally), explicitly evaluate:

* **Safe API Loopholes, Unchecked Preconditions, & Subobject Invariant Bypass**:
  Check whether safe constructors, `pub fn` / `pub extern "C" fn` entry points,
  generic trait bounds, or `Deref` coercions allow safe callers to violate
  safety invariants without writing `unsafe`:
    1.  **Safe `pub fn` / `pub extern "C" fn` Relying on Unchecked Caller or
        System-Phase Preconditions**: Audit every safe function that contains an
        `unsafe` block or stores an unvalidated raw pointer/slice for later
        dereference by safe methods (such as through a safe trait). If its `//
        SAFETY:` relies on caller, boot-phase, interrupt, or CPU-state
        invariants not enforced at runtime—e.g., *"only called during system
        halt/panic"*, *"interrupts disabled"*, *"after `ConstructFirstThread`"*
        (note `current_get()` is **non-null** on ARM64 and RISC-V before
        `ConstructFirstThread` completes!), or *"target CPU is offline and not
        the calling CPU"*—it **must** be marked `pub unsafe fn` or `pub unsafe
        extern "C" fn` with a `# Safety` doc comment.
    2.  **Nullable C/FFI `(ptr, len)` Slice Construction**: Flag
        `core::slice::from_raw_parts` / `core::slice::from_raw_parts_mut` on
        C/FFI pointers unless `ptr` is guaranteed non-null and aligned even when
        `len == 0`; require `zr::slice_from_raw_parts[_mut]` when empty C
        buffers may pass `nullptr`.
    3.  Safe initializers accepting raw magic/discriminant values (e.g.,
        `init(magic: u32)`) that could trigger an unchecked C++ downcast
        (`static_cast<Derived*>`).
    4.  Safe methods on a base type reachable via `Deref` or `.as_base()` (e.g.,
        `WaitQueueBase::collection_mut`) that bypass an `unsafe` invariant on a
        derived type (`OwnedWaitQueue`), or outer `Deref` wrapper `as_mut_ptr`
        methods that return the wrapper's address instead of forwarding to the
        inner C++ lock/object when feature-gated prefix fields (`lock_dep`)
        shift the inner offset.
    5.  Safe token reborrow helpers returning a by-value token (`reborrow(&mut
        self) -> Token`) that can be passed to a lock-releasing (`TA_REL`)
        method without disarming the owning guard (causing a double-release on
        `Drop`).
    6.  **Generic `unsafe trait` Relaxation & Wrapper Policy Bounds**: When
        relaxing an `unsafe trait`'s contract (e.g., widening a lock-policy
        trait from exclusive-only to shared-or-exclusive) or implementing
        generic policy traits over wrapper types (e.g., `LockdepTracked<L, P>`),
        audit every safe generic API and proc-macro bounded on that trait so
        shared-lock policies cannot obtain aliasing `&mut T` references without
        an `ExclusiveLockPolicy` subtrait bound, constrain generic wrapper
        parameters tightly (e.g., requiring `LP = P` rather than leaving `LP`
        independent of `P`) so safe callers cannot bypass policy restrictions by
        mixing mismatched type parameters, and ensure split hook sequences
        (`pre_validate` + `post_validate_acquire`) are documented in `# Safety`.
    7.  **Soundness Gaps via `debug_assert!`, Thread-Bound `!Send + !Sync`
        Types, & Forged Lock Tokens**:
        * Verify that preconditions required for soundness (e.g., interrupts
          being disabled to prevent preemption and UB on per-CPU state) are
          enforced with release-build `assert!()` rather than `debug_assert!()`
          whenever reachable by safe callers.
        * If a type requires being dropped or manipulated on the same thread it
          was created on (e.g., tied to `current_thread`, such as
          `ContentionTimer` or `AutoPreemptDisabler`), ensure it is explicitly
          `!Send + !Sync` (e.g., via `PhantomData<*mut ()>`).
        * Flag manual creation of forged lock tokens (e.g., `unsafe {
          LockToken::new() }`) used to bypass lock guards and form shared
          references while a mutable reference may be held, and verify that
          slice projections or `get_mut` calls do not create overlapping `&mut`
          and `&` references to the same elements.
* **Interrupt Re-Entrancy & `UnsafeCell` Read-Modify-Write Aliasing**: When an
  `unsafe fn` can run with interrupts enabled, document any requirements on
  interrupt handlers (e.g., balancing lockup detector tracking calls), and avoid
  creating temporary `&mut T` references for read-modify-write operations on
  per-CPU `UnsafeCell` state that an interrupt handler could re-entrantly access
  (use raw pointer `read()` and `write()` instead).
* **Inline `asm!` Options & Early-Boot / Panic Handler Fallibility**:
    * Audit `core::arch::asm!` options (`nostack`, `pure`, `readonly`,
      `preserves_flags`). Instructions that modify page tables / address spaces
      (`cr3`, `ttbr*`, `satp`) or stack pointers can switch or remap the active
      stack from the compiler's perspective and must **never** specify
      `options(nostack)` (nor `preserves_flags` when flags are clobbered).
    * In panic, crashlog, halt, and reboot paths (reachable before per-CPU,
      microarch, or SMP initialization completes), never `.unwrap()` optional
      early-boot state in a way that recursively panics instead of falling
      through to fallback reboot/halt paths, and ensure early-boot allocation
      failures leave global/SMP state consistent for later init stages.
* **Propagating Subobject & Transitive C++ Preconditions into `# Safety`**:
  Ensure `pub unsafe fn`s on base types document conditional derived-type
  (`OwnedWaitQueue`) invariants in `# Safety` and at `// SAFETY:` call sites,
  and ensure FFI facade functions document transitive C++ scheduler and
  transaction preconditions (`THREAD_RUNNING`, blocking permitted,
  `AssertNumLocksHeld(1)`, `ChainLockTransaction` not finalized on entry and
  finalized on exit).
* **FFI Callback Trait Execution Context & Non-Aliasing**: When a safe Rust
  trait is invoked from C++ with interrupts disabled or locks/transactions held,
  require `# Execution Context / Panics` docs on the trait and a caller `#
  Safety` precondition that no conflicting proof/guard (`ChainLockProof` /
  `OwnerGuard`) is live across the call.
* **Pinning (`#[pin_data]`, `Pin<kalloc::Box<T>>`) & `PinnedDrop` Soundness**:
  Verify `#[pin_data]` structs use `#[pin] _pin: PhantomData<PhantomPinned>`
  (never unpinned `PhantomData<PhantomPinned>`, and never bare `PhantomPinned`
  on FFI-reachable types), `!Unpin` is preserved on `AtomicPtr`-only
  address-sensitive wrappers, heap-allocated `!Unpin` types retain
  `Pin<kalloc::Box<T>>`, and `PinnedDrop::drop(self: Pin<&mut Self>)` does not
  violate `# Safety` aliasing claims while background threads hold `&Self`.
* **`// SAFETY:` Placement, Accuracy, Compile-Time Proofs, & Unused `unsafe`**:
  Verify that `// SAFETY:` comments only appear immediately above an `unsafe`
  block or `unsafe impl` (never above safe assignments), that any code
  expressions cited in `// SAFETY:` match the actual code, that compile-time
  layout/size invariants relied on by `// SAFETY:` (e.g., stack guard sizes
  matching a constant) are enforced via `zr::static_assert!`, and flag
  unnecessary `unsafe { ... }` blocks around safe calls/operations (which fail
  builds under `#![deny(unused_unsafe)]`).

### 9. Code Formatting (`Model: "flash"`)

Delegate to a `flash` subagent:

Use the 'format-code' fx tool to check that the current commit has been
correctly formatted (ensure any working-tree changes made by `fx format-code`
are reverted after capturing the diff so the working tree remains clean). For
any `.rs`, `.cc`, and `.h` files in the commit, explicitly check all added lines
to make sure they are `<=100` characters in width—including comments (`//`,
`///`, `//!`), code/strings inside macro invocations (`dprintf!`, `kprintln!`,
`assert!`, etc.), and Rust function signature lines at 101+ columns where
`rustfmt` wraps the opening `{` onto its own line without wrapping the signature
itself (suggest a `where` clause). If `fx format-code` (`rustfmt`) struggles
with multi-line attributes in Rust macros (such as `#[doc = concat!(...)]`),
suggest restructuring them onto single lines for idempotent formatting; if
`rustfmt` reformats macro invocations (such as `cfg_select!`) in a way that
strips inner `// SAFETY:` comments, require adding `#[rustfmt::skip]` to the
enclosing function or moving the comments outside the macro to preserve safety
documentation.

For Rust in places where doc comments can go (above functions, structs, members,
private types/constants with explanatory comments, etc.) if there is a '//'
comment determine if that is a mistake or should be a doc comment. In both `///`
and module-level `//!` doc comments, check that a blank `///` / `//!` line
separates any numbered or bulleted list (`- `, `* `, `1. `) from **both** a
preceding introductory line and a subsequent paragraph so `rustdoc` does not
collapse list items into a single paragraph.

Scan added identifiers (register/constant/type names), comments, docstrings,
strings, and the commit message for **non-ASCII Unicode punctuation** (em-dashes
`—`, en-dashes `–`, curly smart quotes/apostrophes `“”‘’`, non-breaking
spaces—flagged by Gerrit's `confusing_characters` check), repeated consecutive
words (`"the the"`), British `-ise`/`-isation` spellings (`"initialised"` ->
`"initialized"`), transposed-letter typos (e.g., `"TRASNIENTCFG"` instead of
`"TRANSIENTCFG"`, `"readablity"` instead of `"readability"`), and common Gerrit
Spellchecker warnings (e.g., `"re-use"` instead of `"reuse"`, `"defered"`
instead of `"deferred"`).

Check added or modified C++, Rust, and `BUILD.gn` files for common `clang-tidy`,
header, and build hygiene warnings: any `TODO:` marker without a bug link or
owner—including mid-line markers such as `// FOO TODO:`
(`TODO(https://fxbug.dev/...):` for `google-readability-todo`), single-macro
`#if defined(FOO)` / `#if !defined(FOO)` guards instead of concise `#ifdef FOO`
/ `#ifndef FOO` with matching `#endif // FOO` comments
(`readability-use-concise-preprocessor-directives`), mismatched parameter names
between `.h`/forward declarations and `.cc` definitions
(`readability-inconsistent-declaration-parameter-name`), missing direct
`#include`s in `.h` / `*_layout.h` headers (Include-What-You-Use), signed
integer operands in bitwise expressions (`bugprone-signed-bitwise`, e.g., use
unsigned `14u` literals), Cisms in `.cc` translation units (`#include
<stdbool.h>`, `(void)` parameter lists), C++ methods modified to call `const`
FFI functions that can now be marked `const`
(`readability-make-member-function-const`), unused `import("*.gni")` lines in
modified `BUILD.gn` files, and missing `visibility = [ ":*" ]` on internal
`*-bindings` GN targets.

Summarize any issues in a report.

## Report

Each of the evaluation steps, if they needed to be run, will have produced their
own report artifact (written directly by the subagent or by you). Examine all of
the step reports (including the structured findings in `<Artifact Directory
Path>/scratch/step4a_review.json` alongside `step4a_fuchsia_review.md` and
`step4b_zircon_checklist.md`), deduplicate overlapping findings across steps
(for example between Step 3, Step 4a, Step 4b, and Step 8, preserving
`[Pre-existing]` tags and concrete file/line anchors), and provide a summarized
version of any issues or actionable resolutions along with an overall
recommendation on whether this change is ready for human review.
