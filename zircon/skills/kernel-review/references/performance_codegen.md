# Performance and code generation analysis

Step 5 (Tier 4 / Post-Gate 3) execution and analysis guide.

## Analysis levels

*   **`none`** (default): Skip Step 5.
*   **`brief`**:
    *   **Reuse the existing build configuration** (from Step 2, or the current
        build directory if Step 2 was skipped). Do **not** run `fx set`, change
        build arguments, or compile additional architectures.
    *   **At most one additional incremental build (`HEAD~1` baseline)**:
        1.  Using Step 2 output at `HEAD` (or building only the affected
            target(s) at `HEAD` if Step 2 was skipped), disassemble **only** the
            modified or added functions
            (`llvm-objdump --disassemble-symbols=<sym>`).
        2.  If a before/after comparison applies (e.g., modifying existing
            functions or converting C++ to Rust), perform **one** incremental
            `HEAD~1` build of only the affected target(s) and extract baseline
            disassembly (subject to the working-tree guard below).
    *   **No experimental edits or rebuilds**: Recommend improvements from
        source and disassembly without modifying code.
*   **`thorough`** (only when explicitly requested):
    *   Analyze both `x86` and `arm64` objdumps (building both architectures if
        not already built).
    *   For behavior-preserving changes (e.g., C++ to Rust conversions),
        evaluate performance parity against the `HEAD~1` baseline.
    *   For new logic/behaviors, check whether codegen is obviously suboptimal
        and test minor candidate edits if needed.

**Working-tree guard**: Before any `HEAD~1` baseline checkout or experimental
candidate edit, confirm Step 0 reported a clean working tree and no sibling
subagent is reading the tree. Immediately revert any candidate edits and restore
the saved branch name (or Step 0 immutable commit hash if detached) afterward.
If the tree was dirty in Step 0, skip `HEAD~1` checkouts and candidate edits and
note the limitation.

## Kernel-only builds for disassembly

For `//zircon/kernel` code, build **only** the unstripped kernel ELF rather than
a full `fx build`:

```posix-terminal
fx [--dir=<build_dir>] build \
  kernel_<arch>.<switchset>[-<variant>]/<kernel_target>
# Examples:
fx --dir=out/arm build kernel_arm64.lk_debug_level_2/vmzircon.with-tests
fx build kernel_x64.lk_debug_level_0/vmzircon
```

*   Match `<arch>` (`x64`, `arm64`, `riscv64`) to `<build_dir>` (omit `--dir`
    for the default build dir). The output ELF is written directly to
    `<build_dir>/kernel_<arch>.<switchset>[-<variant>]/<kernel_target>`.
*   Reuse the `kernel_*` switchset already populated in `<build_dir>` (keeping
    it identical between `HEAD` and `HEAD~1`), e.g. `lk_debug_level_2` (with
    debug asserts, matching `eng`; target `vmzircon.with-tests`) or
    `lk_debug_level_0` (without debug asserts, matching `user`/`userdebug`;
    target `vmzircon`), plus any active variant suffix (e.g. `-kasan`). Never
    use `kernel_<arch>.static-checks` (unoptimized).
*   In `thorough` mode (or when a large dispatcher's only other callers are
    `#[cfg(ktest)]` unit tests), also inspect `lk_debug_level_0/vmzircon`: with
    `#[cfg(ktest)]` compiled out, ThinLTO can inline a multi-kilobyte
    single-caller handler (e.g., `vmexit_handler`) into a blocking loop and pin
    cold-arm stack spills across `block`/`HLT` unless marked `#[inline(never)]`.

## Two-phase execution

### Phase A: Disassembly collection

Locate or minimally build the affected target(s) above, resolve mangled symbol
names for modified/added functions, extract `llvm-objdump
--disassemble-symbols=<sym>` at `HEAD` (and `HEAD~1` when applicable under the
working-tree guard) into `<Artifact Directory Path>/scratch/`, and run
`fx bazel shutdown` when all builds finish.

### Phase B: Assembly and stack analysis

Analyze the scratch disassembly files and source diff in one pass and write
`step5_performance.md` (with `UserFacing: true`). Label each finding as either a
**regression vs. baseline** (introduced by `HEAD`) or a **non-regression
improvement** (pre-existing, parity-preserving, or new uncalled code with no
`HEAD~1` regression). Explicitly check for:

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
    *   **`saturating_sub` obscuring hot-loop bounds checks**:
        `limit.saturating_sub(op)` can hide `op <= limit` and `op + len <=
        limit` from LLVM, leaving `split_at_mut` or backedge panic branches in
        `lk_debug_level_0`. Prefer `if op > limit || len > limit - op` or
        `op.checked_add(len)` over plain `op + len` unless an existing invariant
        proves no overflow.
*   **Cold-path outlining**: Verify `core::hint::cold_path()` placement against
    disassembly (see
    [Cold-path hint placement](zircon_checklist.md#cold-path-hint-placement)).
    Inside hot loops and dispatchers, outline cold multi-argument `dprintf!` /
    `kprintln!` diagnostic blocks into `#[cold] #[inline(never)]` helpers taking
    scalar arguments so `[core::fmt::rt::Argument; N]` buffers are not allocated
    in the hot function's SafeStack prologue.
*   **Struct hot-field ordering, cross-language FFI inlining, and constant
    arrays**:
    *   On performance-critical structs containing large aligned arrays/buffers
        (e.g., `>= 128 B`), check whether `repr(Rust)` places the large buffer
        at offset `0` and pushes hot scalar/pointer/atomic fields past `+0x7f`
        (`disp32` on `x86_64`); use `#[repr(C)]` with hot fields first
        (`+0x00..+0x7f`, `disp8`) and large cold buffers last.
    *   On any tiny hot-path `#[unsafe(no_mangle)] extern "C" fn` accessor or
        FFI shim (not only inline `asm!` wrappers), add `#[inline]` (with
        `#[expect(unused_attributes)]` if needed) so cross-language ThinLTO
        emits `inlinehint` and inlines it into C++ callers.
    *   Precompute `const` `[u32; N]` arrays instead of calling
        `.as_chunks::<N>()` at runtime on constant byte slices.
*   **Debug-build alignment checks and repeated TLS fetches**: Dereferencing raw
    pointers (`*ptr`, `&*ptr`, `&mut *ptr`, `(*ptr).field`, `NonNull::as_ref`)
    in debug builds (`lk_debug_level_2`) emits runtime alignment tests and
    `panic_misaligned_pointer_dereference` when alignment is not statically
    proven (including `arm64` `arch_get_current_thread()`; see
    [Provenance review](concurrency_and_provenance.md#provenance-review)). Avoid
    re-fetching `thread::current_get()` across helper calls when `t` was already
    fetched, and restructure where sound so alignment is statically known.
*   **Cross-architecture codegen comments**: When commenting on instruction
    sequences, register pressure, or TLS accesses in architecture-independent
    kernel code, qualify architecture-specific details (e.g., `arm64` vs.
    `x86_64` `%gs:`) rather than describing one architecture as universal.
