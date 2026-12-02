# Unsafe Rust checklist

Step 7 (Tier 2) Zircon-specific structural soundness checklist, applied
alongside
[Provenance review](concurrency_and_provenance.md#provenance-review),
[Pinning fidelity and soundness](ffi_and_api_hygiene.md#pinning-fidelity-and-soundness),
and the local `unsafe-rust-review` proof-obligation audit in a single combined
subagent.

## Safe API loopholes, unchecked preconditions, and subobject invariant bypass

Check whether safe constructors, `pub fn` / `pub extern "C" fn` entry points,
generic trait bounds, or `Deref` coercions allow safe callers to violate safety
invariants without writing `unsafe`:

1.  **Safe `pub fn` / `pub extern "C" fn` relying on unchecked caller or
    system-phase preconditions**: Audit every safe function that contains an
    `unsafe` block or stores an unvalidated raw pointer/slice for later
    dereference by safe methods (such as through a safe trait). If its
    `// SAFETY:` relies on caller, boot-phase, interrupt, or CPU-state
    invariants not enforced at runtime (e.g., *"only called during system
    halt/panic"*, *"interrupts disabled"*, *"after `ConstructFirstThread`"* --
    note `current_get()` is **non-null** on ARM64 and RISC-V before
    `ConstructFirstThread` completes -- or *"target CPU is offline and not the
    calling CPU"*), it **must** be marked `pub unsafe fn` or
    `pub unsafe extern "C" fn` with a `# Safety` doc comment.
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
        reachable by safe callers.
    *   If a type requires being dropped or manipulated on the same thread it
        was created on (e.g., tied to `current_thread`, such as
        `ContentionTimer` or `AutoPreemptDisabler`), ensure it is explicitly
        `!Send + !Sync` (e.g., via `PhantomData<*mut ()>`).
    *   Flag manual creation of forged lock tokens (e.g.,
        `unsafe { LockToken::new() }`) used to bypass lock guards and form
        shared references while a mutable reference may be held, and verify that
        slice projections or `get_mut` calls do not create overlapping `&mut`
        and `&` references to the same elements.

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
*   **FFI callback trait execution context and non-aliasing**: When a safe Rust
    trait is invoked from C++ with interrupts disabled or locks/transactions
    held, require `# Execution Context / Panics` docs on the trait and a caller
    `# Safety` precondition that no conflicting proof/guard (`ChainLockProof` /
    `OwnerGuard`) is live across the call.

## Safety comment placement, compile-time proofs, and unused unsafe

*   Verify `// SAFETY:` comments appear only immediately above an `unsafe` block
    or `unsafe impl` (never above safe assignments).
*   Verify any code expressions cited in `// SAFETY:` match the actual code.
*   Verify compile-time layout/size invariants relied on by `// SAFETY:` (e.g.,
    stack guard sizes matching a constant) are enforced via
    `zr::static_assert!`.
*   Flag unnecessary `unsafe { ... }` blocks around safe calls/operations (which
    fail builds under `#![deny(unused_unsafe)]`).
