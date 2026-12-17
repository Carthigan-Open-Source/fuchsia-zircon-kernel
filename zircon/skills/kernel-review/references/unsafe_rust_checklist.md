# Unsafe Rust checklist

Step 7 (Tier 2) Zircon-specific structural soundness checklist, applied
alongside
[Provenance review](concurrency_and_provenance.md#provenance-review),
[Pinning fidelity and soundness](ffi_and_api_hygiene.md#pinning-fidelity-and-soundness),
and the local `unsafe-rust-review` proof-obligation audit in a single combined
subagent.

## Safe API loopholes, unchecked preconditions, and subobject invariant bypass

Check whether safe constructors, `pub fn` / `extern "C" fn` entry points,
generic trait bounds, or `Deref` coercions allow safe callers to violate safety
invariants without writing `unsafe`:

1.  **Safe `pub fn` / `extern "C" fn` relying on unchecked caller or
    system-phase preconditions**: Audit every safe function that contains an
    `unsafe` block or stores an unvalidated raw pointer/slice for later
    dereference by safe methods (such as through a safe trait). If its
    `// SAFETY:` relies on caller, boot-phase, interrupt, or CPU-state
    invariants not enforced at runtime (e.g., *"only called during system
    halt/panic"*, *"interrupts disabled"*, *"after `ConstructFirstThread`"* --
    note `current_get()` is **non-null** on ARM64 and RISC-V before
    `ConstructFirstThread` completes -- or *"target CPU is offline and not the
    calling CPU"*), it **must** be marked `unsafe fn` or `unsafe extern "C" fn`
    (keeping its visibility; `#[unsafe(no_mangle)]` `rust_*` exports omit `pub`)
    with a `# Safety` doc comment.
2.  **Nullable C/FFI `(ptr, len)` slice construction**: Flag
    `core::slice::from_raw_parts` / `core::slice::from_raw_parts_mut` on C/FFI
    pointers unless `ptr` is guaranteed non-null and aligned even when
    `len == 0`; require `zr::slice_from_raw_parts[_mut]` when empty C buffers
    may pass `nullptr`.
3.  **Raw magic/discriminant downcasts**: Flag safe initializers accepting raw
    magic or discriminant values (e.g., `init(magic: u32)`) that could trigger
    an unchecked C++ downcast (`static_cast<Derived*>`).
4.  **Base-type `Deref` and `as_mut_ptr` offset bypasses**: Flag safe methods on
    a base type reachable via `Deref` or `.as_base()` (e.g.,
    `WaitQueueBase::collection_mut`) that bypass an `unsafe` invariant on a
    derived type (`OwnedWaitQueue`), or outer `Deref` wrapper `as_mut_ptr`
    methods that return the wrapper's address instead of forwarding to the inner
    C++ lock/object when feature-gated prefix fields (`lock_dep`) shift the
    inner offset.
5.  **Safe token reborrow double-release**: Flag safe token reborrow helpers
    returning a by-value token (`reborrow(&mut self) -> Token`) that can be
    passed to a lock-releasing (`TA_REL`) method without disarming the owning
    guard (causing a double-release on `Drop`).
6.  **Generic `unsafe trait` relaxation and wrapper policy bounds**: When
    relaxing an `unsafe trait`'s contract (e.g., widening a lock-policy trait
    from exclusive-only to shared-or-exclusive) or implementing generic policy
    traits over wrapper types (e.g., `LockdepTracked<L, P>`), audit every safe
    generic API and proc-macro bounded on that trait so shared-lock policies
    cannot obtain aliasing `&mut T` references without an `ExclusiveLockPolicy`
    subtrait bound, constrain generic wrapper parameters tightly (e.g.,
    requiring `LP = P` rather than leaving `LP` independent of `P`) so safe
    callers cannot bypass policy restrictions by mixing mismatched type
    parameters, and ensure split hook sequences (`pre_validate` +
    `post_validate_acquire`) are documented in `# Safety`.
7.  **Soundness gaps via `debug_assert!`, thread-bound `!Send + !Sync` types,
    and forged lock tokens**:
    *   Verify preconditions required for soundness (e.g., interrupts disabled
        to prevent preemption and UB on per-CPU state) are enforced with
        release-build `assert!()` rather than `debug_assert!()` whenever
        reachable by safe callers. On cold paths, replace
        `debug_assert!(opt.is_some())` + `unsafe { opt.unwrap_unchecked() }`
        with `.expect(...)`, since `debug_assert!` compiles out at
        `lk_debug_level_0`.
    *   Do not treat `KMutex` / `CriticalMutex` / `BrwLock` acquisition as a
        release-build check. The fast (uncontended) lock path (reached through
        `ksync::lock!` and the `#[guarded]` `lock_*()` accessors, e.g.,
        `lock_lock()`) checks calling context and re-entrancy
        (`!blocking_disallowed()`, `num_spinlocks_held() == 0`, owner is not the
        current thread) only with `debug_assert!`, which `lk_debug_level_0`
        builds compile out (even though `BrwLock`'s contended paths assert
        `!blocking_disallowed() && num_spinlocks_held() == 0` in release
        builds). A `// SAFETY:` comment or `# Panics` section must never claim
        the lock verifies or panics on those conditions; they stay caller
        obligations under `# Safety`. Conversely, a check that panics in every
        build (e.g., `assert_no_transaction_active()`, the Rust form of C++
        `TA_EXCL(chainlock_transaction_token)`) is not a caller obligation:
        document it under `# Panics`, not `# Safety`. Its debug-only sibling
        `debug_assert_no_transaction_active()` remains a `# Safety` obligation.
    *   If a type requires being dropped or manipulated on the same thread it
        was created on (e.g., tied to `current_thread`, such as
        `ContentionTimer` or `AutoPreemptDisabler`), ensure it is explicitly
        `!Send + !Sync` (e.g., via `PhantomData<*mut ()>`).
    *   Flag manual creation of forged lock tokens (e.g.,
        `unsafe { LockToken::new() }`) used to bypass lock guards and form
        shared references while a mutable reference may be held, and verify that
        slice projections or `get_mut` calls do not create overlapping `&mut`
        and `&` references to the same elements.
8.  **Per-type `LockClass` tokens on `&self` methods**: A `LockClass` is shared
    by every instance of a type, so a `LockToken<'_, Class>` proves only that
    *some* instance's lock is held. Flag safe `&self` methods that take a bare
    `&LockToken<...>` / `&mut LockToken<...>` parameter and call `KCell::get` /
    `KCell::get_mut` on `self`'s cells, because a safe caller can pass the token
    obtained by locking a different instance. Such a method must be an
    `unsafe fn` whose `# Safety` requires that the token came from locking
    `self`, or must take the already-projected fields from `guard.fields()` /
    `guard.fields_mut()` instead of a token. When adding `unsafe impl Sync` to a
    type, audit **every** safe `&self` method (including untouched,
    `pub(super)` / `pub(crate)`, and trait `impl` methods) for this `LockToken`
    identity loophole.
9.  **Two-phase C++ init facades and safe `*_current` helpers**: When a C++ type
    is usable only after a second step (`Create` + `Initialize`), do not expose
    a safe Rust facade that lets safe methods run on the half-initialized
    object. Guard the gap with `unsafe` (naming the missing step in `# Safety`)
    or a typestate wrapper that yields the usable type only after the second
    step succeeds. Safe `*_current` helpers that can run on kernel-only threads
    must use `ThreadDispatcher::try_get_current()` and handle `None` rather than
    assuming the current thread has a `ThreadDispatcher`.
10. **Raw-pointer and pinned-drop RAII guards, `MaybeUninit` slices, subobject
    `Send + Sync`, and finalization**:
    *   RAII guards that store a raw pointer into caller-owned storage must
        carry the borrow as a lifetime parameter (e.g.,
        `PhantomData<&'a mut MaybeUninit<T>>`) so safe code cannot let the guard
        outlive, move, or alias that storage.
    *   Whenever a `!Unpin` / `#[pin_data(PinnedDrop)]` object is initialized in
        place in a stack `MaybeUninit<T>` (including in unit tests), guard it
        with a local RAII drop guard before any fallible or short-circuiting
        `assert_ok!` or `?` so early returns uphold Rust's `Pin` drop guarantee.
    *   Prefer safe slicing (`&buf[..n]`, `split_at_mut`) plus
        `MaybeUninit::assume_init_ref` / `assume_init_mut` over rebuilding a
        slice with `slice::from_raw_parts[_mut]`, so only the initialization
        claim needs a `// SAFETY:` proof and bounds stay checked.
    *   When a type with `UnsafeCell` or `NonNull` fields is embedded as a
        subobject of a `RefPtr<T>` pointee, add `unsafe impl Send` / `Sync` on
        that subobject *only* when the subobject's own safe API upholds the lock
        or protocol named in its `// SAFETY:` comment (e.g., safe `&self`
        methods cannot race without holding the parent's lock); otherwise keep
        the fields inside `KCell` or behind `unsafe` methods. Pair the enclosing
        type with a compile-time `Send + Sync` assertion so a later field cannot
        silently remove the bound.
    *   `#[must_use]` only warns; safe code can still discard or
        `mem::forget` a handle. When skipping a finalization step would break a
        soundness or resource invariant, expose a scoped closure API
        (`Type::with(|x| ...)`) that performs the finalization itself, and
        reserve `#[must_use]` for values whose loss is only a logic error.

## Interrupt re-entrancy and UnsafeCell aliasing

When an `unsafe fn` can run with interrupts enabled, document any requirements
on interrupt handlers (e.g., balancing lockup detector tracking calls), and
avoid creating temporary `&mut T` references for read-modify-write operations on
per-CPU `UnsafeCell` state that an interrupt handler could re-entrantly access
(use raw pointer `read()` and `write()` instead).

## Inline asm options and early-boot or panic fallibility

*   Audit `core::arch::asm!` options (`nostack`, `pure`, `readonly`,
    `preserves_flags`). Instructions that modify page tables / address spaces
    (`cr3`, `ttbr*`, `satp`) or stack pointers can switch or remap the active
    stack from the compiler's perspective and must **never** specify
    `options(nostack)` (nor `preserves_flags` when flags are clobbered).
*   Do not use `options(pure, readonly)` to read an architectural register
    mutated by another `asm!` block: the Rust Reference promises `pure` +
    `readonly` outputs depend only on direct inputs or values read from memory,
    not `asm!`-mutated registers.
*   Zero-input `options(pure, nomem)` tells LLVM the output is invariant across
    the entire post-inlining function with no dependency edge on a
    register-mutating `asm!` or call (`msr tpidr_el1`, `mv tp`), so LLVM can
    hoist even a *single* post-install read above the setter or sink a
    pre-install read below it (not just CSE paired reads). Forbid both pre- and
    post-install pure reads in the same post-inlining function (use a non-`pure`
    read, or `#[inline(never)]` on the transition and side-effecting
    continuations, since a wrapper that only executes the pure read can still be
    inferred `memory(none)`), with matching `# Safety` obligations on both the
    reader and the setter.
*   Never emit destructive cache-invalidation `asm!` (`cbo.inval`, `dc ivac`)
    from any safe `fn` or `extern "C" fn` (even with `options(nostack)`), and
    advance range loops with `checked_add(stride)` rather than `start += stride`
    when `end > usize::MAX - stride + 1`.
*   Inside `global_asm!`, avoid AArch64 `.arch` downgrades (AArch64 has no
    `.arch` push/pop, so `.arch armv8-a+crc` permanently downgrades subsequent
    `global_asm!` blocks concatenated in the same CGU/LTO unit); prefer `s3_*`
    encodings, and pair `.arch_extension` with its `no` form only when the
    target baseline leaves that feature off.
*   In panic, crashlog, halt, and reboot paths (reachable before per-CPU,
    microarch, or SMP initialization completes), never `.unwrap()` optional
    early-boot state in a way that recursively panics instead of falling through
    to fallback reboot/halt paths, and ensure early-boot allocation failures
    leave global/SMP state consistent for later init stages.

## Subobject, transitive C++, and FFI callback contracts

*   **Propagating preconditions into `# Safety`**: Ensure `pub unsafe fn`s on
    base types document conditional derived-type (`OwnedWaitQueue`) invariants
    in `# Safety` and at `// SAFETY:` call sites, and ensure FFI facade
    functions document transitive C++ scheduler and transaction preconditions
    (`THREAD_RUNNING`, blocking permitted, `AssertNumLocksHeld(1)`,
    `ChainLockTransaction` not finalized on entry and finalized on exit).
*   **Raw `*mut T` materialized as `&mut T` / `&mut [T]`**: When an `unsafe fn`
    turns a raw `*mut T` (or `(ptr, len)`) parameter into `&mut T` or
    `&mut [T]`, its `# Safety` must state that the memory is **initialized** and
    valid for **both reads and writes** for the borrow's duration (in addition
    to alignment and exclusivity). "Valid for writes" alone describes an
    out-pointer; for those, keep `*mut T` or `&mut MaybeUninit<T>` and write
    through it instead of forming `&mut T`.
*   **`kalloc::Box` is assumed non-aliasing**: For `T: Unpin`, moving or passing
    a `Box<T>` asserts unique access to its contents (`T: !Unpin` suppresses
    unique retags on move for pinned self-referential types), so `# Safety` and
    `// SAFETY:` comments must not rely on another pointer or reference to an
    `Unpin` pointee staying valid across it. For the `Box::as_ptr` and
    `Box::as_mut_ptr` rules, see
    [Provenance review](concurrency_and_provenance.md#provenance-review).
*   **FFI callback trait execution context and non-aliasing**: When a safe Rust
    trait is invoked from C++ with interrupts disabled or locks/transactions
    held, require `# Execution Context / Panics` docs on the trait and a caller
    `# Safety` precondition that no conflicting proof/guard (`ChainLockProof` /
    `OwnerGuard`) is live across the call.

## Secret-bearing types and cryptographic context scrubbing

Apply to any type holding key material, entropy, or intermediate hash/MAC state
(e.g., `EntropyPool` and `Sha256Ctx` in `zircon/kernel/lib/crypto`):

*   **Inline secrets are `!Unpin` and initialized in place**: A safe Rust type
    that stores secret bytes inline and scrubs them with
    `explicit_memory::mandatory_memset` (e.g., `EntropyPool`) must be `!Unpin`
    (`#[pin_data(PinnedDrop)]` plus `#[pin] _pin: PhantomData<PhantomPinned>` or
    another `!Unpin` `#[pin]` field; `#[pin_data(PinnedDrop)]` alone does not
    suppress `Unpin`) and constructed in place with `PinInit`. Moving or copying
    it by value (returning `Self`, `KCell::new(value)`, `ptr::read`,
    struct-update syntax) leaves an unscrubbed copy at the source that no
    destructor visits. Hand contents to consumers through non-copying views
    (`Pin<&mut Self>`, a `&[u8]` borrowed for the call), and scrub any temporary
    derived from them before it leaves scope. (Opaque C/FFI context wrappers
    that are created uninitialized and driven only through `unsafe` APIs
    documented not to move after `init`, such as `Sha256Ctx`, are governed by
    the next bullet.)
*   **Opaque C/FFI crypto contexts scrub the context storage on drop**: A Rust
    wrapper around an opaque C context (e.g., `Sha256Ctx`) must scrub the full
    context storage (`size_of_val(&self.ctx)`, or `size_of::<Self>()` only for a
    single-field `OpaqueBytes` wrapper with no drop-glued or
    validity-constrained fields such as `Canary` or `NonNull`) with
    `mandatory_memset` in `Drop` / `PinnedDrop`, whether or not the computation
    finished. C `*_Final` routines write the digest but leave chaining state
    (and, for keyed constructions, key-derived state) behind in the context
    (e.g., `SHA256_Final` leaves `ctx->h` intact), so finishing is not a scrub.
    If the wrapper is created uninitialized by value (`uninit() -> Self`) rather
    than `!Unpin` + `PinInit`, initialization must be `unsafe` and documented
    that once initialized the value must stay in place until dropped so no
    unwiped stack copy is made.
*   **No elidable stores for scrubbing**: In `Drop` / `PinnedDrop`, never scrub
    secrets with plain assignments (`*x = 0`), `.fill(0)`, or
    `ptr::write_bytes`: the object is dead afterwards, so the compiler may
    delete the stores. Use `explicit_memory::mandatory_memset` (or
    `ptr::write_volatile` for single words), and scrub stack temporaries holding
    digests or key bytes the same way.

## Safety comment placement, compile-time proofs, and unused unsafe

*   Verify `// SAFETY:` comments appear only immediately above an `unsafe` block
    or `unsafe impl` (never above safe assignments).
*   Verify any code expressions cited in `// SAFETY:` match the actual code.
*   Verify deallocation `# Safety` contracts exclude both live references *and*
    concurrent or subsequent accesses through raw pointers.
*   Verify compile-time layout/size invariants relied on by `// SAFETY:` (e.g.,
    stack guard sizes matching a constant) are enforced via
    `zr::static_assert!`.
*   Scope `unsafe { ... }` narrowly to individual unsafe expressions rather than
    wrapping entire macro invocations (e.g., `ktrace` macros).
*   When Step 2 was skipped (`"skip build"`), flag unnecessary `unsafe { ... }`
    blocks around safe calls/operations (otherwise caught by `rustc`'s
    `unused_unsafe` lint, denied under `-Dwarnings` when `deny_warnings` is
    enabled).
