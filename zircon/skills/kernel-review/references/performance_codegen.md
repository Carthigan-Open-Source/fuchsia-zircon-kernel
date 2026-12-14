# Performance and code generation analysis

Step 5 (Tier 4 / Post-Gate 3) execution and analysis guide.

## Analysis levels

*   **`none`** (default): Skip Step 5.
*   **`brief`** (requested as "brief" or "performance analysis" without saying
    "thorough"):
    *   **Reuse the existing build configuration** (from Step 2, or the current
        build directory if Step 2 was skipped). Do **not** run `fx set`, change
        build arguments, or compile additional architectures.
    *   **At most one additional incremental build (baseline without the CL)**:
        1.  Using Step 2 output at `HEAD` (or building only the specific
            affected target(s) at `HEAD` if Step 2 was skipped), disassemble
            **only** the modified or added functions
            (`llvm-objdump --disassemble-symbols=<sym>`).
        2.  If a before/after comparison applies (e.g., modifying existing
            functions or converting C++ to Rust), verify Step 0 reported a clean
            working tree and no sibling subagent is reading the tree.
            Temporarily checkout `HEAD~1`, perform **one** incremental build of
            only the affected target(s), extract baseline disassembly, and
            immediately restore the saved branch name (or the Step 0 immutable
            commit hash if detached). If the working tree was dirty in Step 0,
            skip the `HEAD~1` checkout and note the limitation.
    *   **No experimental edits or rebuilds**: Do **not** modify code or data
        structures to test optimizations; recommend improvements from the source
        and disassembly.
*   **`thorough`** (only when explicitly requested):
    *   Analyze both `x86` and `arm64` objdumps (building both architectures if
        not already built).
    *   For behavior-preserving changes (e.g., C++ to Rust conversions),
        evaluate performance parity against the `HEAD~1` baseline.
    *   For new logic/behaviors, check whether codegen is obviously suboptimal
        and whether minor code/data changes improve it, testing candidate edits
        if needed.
    *   **Working-tree guard**: Before any `HEAD~1` baseline checkout or
        experimental candidate edit, verify Step 0 reported a clean working tree
        and no sibling subagent is reading the tree; immediately revert any
        candidate edits and restore the saved branch name (or the Step 0
        immutable commit hash if detached) afterward. If the working tree was
        dirty in Step 0, skip `HEAD~1` checkouts and candidate edits and note
        the limitation.

## Kernel-only builds for disassembly

When disassembling `//zircon/kernel` code (at `HEAD` if Step 2 was skipped, at
`HEAD~1` for a baseline comparison, or across architectures/candidate edits in
`thorough` mode), build **only** the kernel ELF binary rather than a full
`fx build` (which unnecessarily compiles userspace packages, ZBIs, and Bazel
product bundles):

```posix-terminal
fx [--dir=<build_dir>] build \
  kernel_<arch>.<switchset>[-<variant>]/<kernel_target>
```

For example:

```posix-terminal
fx --dir=out/arm build kernel_arm64.lk_debug_level_2/vmzircon.with-tests
fx build kernel_x64.lk_debug_level_0/vmzircon
```

Choose each component to match the build directory and analysis goal:

*   **Build directory (`--dir=<build_dir>`)**: Omit for the default `fx` build
    directory, or pass `--dir=<build_dir>` for a per-architecture directory
    (e.g., `out/arm`, `out/x64`).
*   **Architecture (`<arch>`)**: `x64`, `arm64`, or `riscv64`, matching
    `<build_dir>`.
*   **Debug level / switchset (`<switchset>`)**: Reuse the `kernel_*` toolchain
    directory already populated in `<build_dir>` (when Step 2 ran) and keep it
    identical between `HEAD` and `HEAD~1`. Common switchsets are
    `lk_debug_level_2` (`LK_DEBUGLEVEL=2`, debug assertions enabled, standard
    for `eng`) and `lk_debug_level_0` (`LK_DEBUGLEVEL=0`, debug assertions
    disabled as in `user`/`userdebug`, useful when `DEBUG_ASSERT` /
    `debug_assert!` obscure hot-path codegen), plus any active toolchain variant
    suffix (e.g., `-kasan`). In `thorough` mode (or when a large dispatcher's
    only other callers are `#[cfg(ktest)]` unit tests), inspect
    `lk_debug_level_0/vmzircon` as well: when `#[cfg(ktest)]` callers are
    compiled out, ThinLTO can inline a multi-kilobyte single-caller handler
    (e.g., `vmexit_handler`) into a thread-blocking loop and pin every cold
    arm's stack spills across `block`/`HLT` unless marked `#[inline(never)]`.
    Never use `static-checks` (`kernel_<arch>.static-checks`), which compiles
    unoptimized (`optimization_mode = "none"`) for static lints only.
*   **Kernel binary (`<kernel_target>`)**: Use `vmzircon.with-tests` when unit
    tests are enabled in the switchset (`lk_debug_level_2`, matching `eng` and
    required for test symbols), or `vmzircon` for a standalone kernel without
    built-in unit tests (faster to link and required in `lk_debug_level_0`). The
    build writes the unstripped ELF directly to
    `<build_dir>/kernel_<arch>.<switchset>[-<variant>]/<kernel_target>` for
    `llvm-objdump`.

## Two-phase execution

### Phase A: Disassembly collection

Model: `"flash"`.

Run in Tier 4 only after Gate 3 passes (Tiers 1-3 reported zero blocking or
code-modifying findings), or in `exhaustive` mode after Step 2 completes. Locate
(or minimally build via the kernel-only target above) the compiled binary/object
files, resolve mangled symbol names for the modified/added functions, run
`llvm-objdump --disassemble-symbols=<sym>` at `HEAD` (and `HEAD~1` if applicable
and the tree is clean with no sibling subagent reading it, restoring the saved
branch/commit hash immediately), run `fx bazel shutdown` when all builds finish,
and write the extracted disassembly to `<Artifact Directory Path>/scratch/`.

### Phase B: Assembly and stack analysis

Model: `"inherit"`.

Analyze the scratch disassembly files and source diff in a single pass and write
the report artifact. Explicitly check for:

*   **Unnecessary or excessive stack usage and SafeStack spills**:
    *   **Address-taking assertions on hot paths (`lk_debug_level_2`)**: Prefer
        `debug_assert!(a != b)` / `debug_assert!(a == b)` over
        `debug_assert_ne!` / `debug_assert_eq!` on hot paths (context switches,
        page faults, lock operations, VM exits) and in the inline helpers they
        call; the `_*_ne!` / `_*_eq!` macros expand to
        `assert_failed(&a, &b, ...)` and force stack/SafeStack address-taking
        spills that grow frames and inhibit ThinLTO inlining.
    *   **`&SmallStruct` SafeStack entry spills**: Pass small `Copy` structs or
        scalar fields by value rather than `&Struct` to out-of-line helpers
        called from hot entry paths so callers do not unconditionally spill the
        struct onto SafeStack just to pass its address.
    *   **SafeStack tail-call inhibition**: Watch for inlining a helper with a
        large stack/SafeStack buffer (e.g., `BatchPQRemove`) into a wrapper that
        otherwise tail-calls a slow path with its own buffer: on `x86_64`
        (`-fsanitize=safe-stack`), any local SafeStack allocation prevents
        tail-call optimization and stacks both frames together.
    *   **Per-syscall `wrapper_*` instantiations**: `#[inline(always)]` syscall
        plumbing (`do_syscall` and its closures) is instantiated once per
        `wrapper_*` entry point, so a spill there is paid by every syscall.
        Check a representative `wrapper_*` on `x86_64` for a SafeStack frame
        (load/adjust/store of `ZX_TLS_UNSAFE_SP_OFFSET`, `%gs:0x18`), and on
        `arm64` (which uses ShadowCallStack rather than SafeStack in the
        kernel) for unexpected stack-frame spills (`sub sp, sp, ...` /
        `stp x29, x30, ...`) or ShadowCallStack pushes (`str x30, [x18], #8`);
        on both, confirm calls that were tail calls before the change still
        are.
    *   **By-value `finish(self)` + `ManuallyDrop::new(self)` on large
        structs**: Passing a large struct (e.g., `>= 64 B`) by value to a
        `finish(self)` method that wraps it in `ManuallyDrop::new(self)` and
        passes `&this.field` to an `#[inline(never)]` helper can cause LLVM to
        allocate *two* stack/SafeStack slots, emit a full stack-to-stack copy
        (`rep movsq` / `ldp`+`stp`), and break tail calls. Prefer a `&mut self`
        `flush(&mut self)` method that resets the guard field (e.g.,
        `self.total = 0`) so `Drop::drop` folds away cleanly.
*   **Isolating `ksync::lock!`, `Recyclable::recycle`, and large stack frames
    with `#[inline(never)]`**:
    *   Do not mark `ksync::lock!` wrapper methods or heavy BTree/page-list
        walks `#[inline]`, and add `#[inline(never)]` if ThinLTO still inlines
        them (keep `#[inline]` on small or single-caller `*_locked` helpers):
        ThinLTO inlining `ksync::lock!` into C++ callers compiled with
        `-fsanitize=safe-stack -fstack-protector-strong` injects SafeStack
        frames and stack canaries and breaks tail calls.
    *   When a method has a lock-free or non-faulting fast path followed by a
        slow path holding `ksync::lock!` or large stack structs (`DeferredOps`,
        `MultiPageRequest`, 1+ KiB handle buffers), outline the slow path into a
        `#[inline(never)]` (and `#[cold]` if rare) helper -- `#[cold]` alone is
        not an inlining barrier -- so LLVM does not reserve the slow path's
        stack/SafeStack frame in the fast-path prologue (especially critical for
        8 KiB `riscv64` stacks). Check symmetric sibling helpers too.
    *   Mark `<T as Recyclable>::recycle` implementations
        `#[cold] #[inline(never)]` so `FFI_ALWAYS_INLINE` C++ destructors are
        not inlined into every `RefPtr<T>` drop site.
*   **Redundant checks, monomorphized walks, and duplicated epilogues**:
    *   **Consecutive `Canary::assert()`**: The magic is read with a volatile
        load, so the compiler cannot merge two checks. Assert once per entry
        point; do not repeat it in an outer method and again in the internal
        `*_locked` helper it calls.
    *   **Large generic walks**: Delegate non-trivial lock/snapshot/recursive
        visitor and callback walks to a helper taking `&mut dyn Trait` /
        `&mut dyn FnMut(...)`, so the walk is emitted once instead of once per
        closure type at every call site.
    *   **Duplicate unlock epilogues**: Wrap `ksync::lock!` in an inner block
        with a single exit (or a labeled `'locked: { ... }` block for multi-exit
        locked scopes: compute a value, leave the block, then branch or
        `return`) so the unlock sequence is not duplicated on every early
        return.
    *   **Bind `guard.token_mut()` once per locked scope**: Repeated
        `guard.token()` / `token_mut()` calls inside one locked scope can emit
        dead `kmutex.rs` `panic_fmt` branches; bind
        `let token = guard.as_mut().token_mut();` once per locked scope.
    *   **`RefPtr` clones on fallible paths**: Borrow
        `handle.as_handle().dispatcher()` across the fallible `?` checks and
        clone the `RefPtr` only once they pass, avoiding a reference-count
        increment/decrement pair and drop glue on each error path.
    *   **Panicking initializers**: Avoid `iter.next().expect(...)` inside
        `InlineArray::try_new_with`; it adds a panic branch and message per
        element. Prefer `InlineArray::try_from_slice_with` when the elements
        come from a slice.
    *   **Loop-invariant reloads across memory-clobbering calls**: Watch for
        flags or atomics (e.g., `free_fill_enabled`) loaded inside an inner
        helper called from a loop whose body calls `memset` or other
        memory-clobbering routines; hoist the combined boolean (e.g.,
        `needs_fill: bool`) once before the loop, provided synchronization
        (e.g., a held lock) or write-once semantics makes the load
        loop-invariant (or a snapshot is valid) and short-circuiting stays
        intact so an atomic is not hoisted out of a gating branch (see
        [Concurrency review](concurrency_and_provenance.md#concurrency-review)).
    *   **`saturating_sub` obscuring hot-loop bounds checks**: In hot loops,
        `limit.saturating_sub(op)` can hide `op <= limit` and
        `op + len <= limit` from LLVM, leaving `split_at_mut` `panic_fmt` or
        backedge `unreachable_default_msg` branches live in `lk_debug_level_0`
        disassembly. Prefer overflow-safe explicit checks for unsigned indices
        -- `if op > limit || len > limit - op` (computing `let next_op = op +
        len` only after the check) or `let Some(next_op) = op.checked_add(len)
        else { ... }; if next_op > limit` -- so LLVM proves both bounds
        directly without risking silent wraparound in `lk_debug_level_0` or a
        pre-branch overflow panic in `lk_debug_level_2`. Use plain `let next_op
        = op + len; if op > limit || next_op > limit` only when an existing
        invariant already proves `op + len` cannot overflow.
*   **Cold-path outlining (`core::hint::cold_path()` and cold `dprintf!`)**:
    Check whether rare, fallback, or diagnostic branches inlined into hot paths
    need `core::hint::cold_path()` to move cold code out of the hot instruction
    stream. Inside hot loops and dispatchers, outline cold multi-argument
    `dprintf!` / `kprintln!` diagnostic blocks into `#[cold] #[inline(never)]`
    helpers taking scalar arguments so `[core::fmt::rt::Argument; N]` buffers
    are not allocated in the hot function's SafeStack prologue.
*   **Struct hot-field ordering, cross-language FFI inlining, and duplicate
    TLS/constant checks**:
    *   On performance-critical structs containing large aligned arrays/buffers
        (e.g., `>= 128 B`), check whether `repr(Rust)` places the large buffer
        at offset `0` and pushes hot scalar/pointer/atomic fields past `+0x7f`
        (`disp32` on `x86_64`); use `#[repr(C)]` with hot fields first
        (`+0x00..+0x7f`, `disp8`) and large cold buffers last.
    *   On any tiny hot-path `#[unsafe(no_mangle)] extern "C" fn` accessor or
        FFI shim (not only inline `asm!` wrappers, e.g.,
        `rust_boot_options_get`), add `#[inline]` (with
        `#[expect(unused_attributes)]` if needed) so cross-language ThinLTO
        emits `inlinehint` and inlines it into C++ callers.
    *   Avoid re-fetching `thread::current_get()` (and repeating `l2`
        null/alignment `ub_check`s) across helper calls when `t` was already
        fetched, and precompute `const` `[u32; N]` arrays instead of calling
        `.as_chunks::<N>()` at runtime on constant byte slices.
    *   **Cross-architecture codegen comments**: When commenting on instruction
        sequences, register pressure, or TLS accesses in
        architecture-independent kernel code, qualify architecture-specific
        details (e.g., `arm64` vs. `x86_64` `%gs:`) rather than describing one
        architecture's instruction model as universal.
*   **Rust raw-pointer dereference alignment checks in debug builds**: In Rust,
    dereferencing a raw pointer (`*ptr`, `&*ptr`, `&mut *ptr`, `(*ptr).field`,
    `NonNull::as_ref`, etc.) can, in debug builds (such as `lk_debug_level_2`),
    emit a runtime alignment test and `panic_misaligned_pointer_dereference`
    branch when the compiler cannot statically prove alignment. Check the
    disassembly and source for these alignment tests and recommend restructuring
    where sound (e.g., retaining/passing references or deriving pointers so
    alignment is statically known).
