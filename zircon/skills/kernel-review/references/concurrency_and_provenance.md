# Concurrency and provenance review

Canonical checklists for Step 6 (Concurrency) and Step 7 (Unsafe Rust and
provenance).

## Concurrency review

Evaluate the change and its surrounding concurrency context for:

*   **Minimal locking and contended slow paths**: Avoid redundant lock
    acquisitions (e.g., when a wrapper makes multiple calls that each acquire
    the same lock or duplicates bounds checks, consolidate into a single inner
    call holding the lock once), and do not acquire a lock solely to read or
    clone an immutable field (e.g., an immutable `RefPtr` whose `clone()` is
    already atomic). Avoid redundant atomic operations on known-contended lock
    paths (e.g., if a trylock or fast-path CAS just failed, call the contended
    slow-path directly rather than re-attempting a back-to-back CAS on a
    known-contended lock word).
*   **Lock scopes, atomic hoisting, and redundant assertions**: Verify lock
    scopes are not widened across operations (such as `thread.resume()`) that
    C++ performed outside the lock, atomic loads are not hoisted out of
    conditional branches, and redundant lock assertions (e.g.,
    `assert_lock_not_held` immediately after `assert_no_transaction_active`) are
    avoided.
*   **Deferred RAII teardown outside spinlock, IRQ-off, preempt-disabled, or
    blocking-drop scopes**: Do not let an owning smart pointer (`RefPtr`,
    `fbl::RefPtr`, `HandleOwner`, `UniquePtr`, `kalloc::Box`) be destroyed
    (including on early-return and `?` paths) while (a) holding a spinlock or
    running with IRQs or preemption disabled, or (b) holding any lock when the
    value may hold the last reference to an object whose destructor blocks,
    takes locks, or re-enters (such as dispatchers, VMOs, or `HandleOwner`).
    Dropping a non-last `RefPtr` or a `kalloc::Box` of a trivially destructible
    type under a blocking mutex is fine. When teardown must be deferred, declare
    the owning binding *outside* an inner `{ ... }` block that holds the C++
    `Guard<...>` or Rust `ksync::lock!` guard, move the value into it under the
    lock, and release it explicitly after the closing `}` (`drop(val)` in Rust,
    `val.reset()` in C++) so the ordering is visible and survives later edits.
*   **Lock fast-path assertions vs. `# Safety`**: Uncontended mutex/brwlock
    context and re-entrancy checks are `debug_assert!`-only; if Step 7 was
    skipped, also apply the `# Safety` vs. `# Panics` rule in
    [unsafe_rust_checklist.md](unsafe_rust_checklist.md#safe-api-loopholes-unchecked-preconditions-and-subobject-invariant-bypass).
*   **Lazy trace argument evaluation**: Runtime trace arguments (such as
    `PerCpu` or active transaction reads for `ktrace`) must be evaluated lazily
    inside the trace macro rather than eagerly before checking whether the trace
    category is enabled.
*   **Manual `UnsafeCell` concurrency and early-boot ordering**: Verify manual
    concurrency via `UnsafeCell` is sound. In particular, when a `// SAFETY:`
    comment claims a global or field is written only during single-threaded
    early boot before secondary CPUs start, verify in the boot init call order
    that the write actually precedes `platform_init_smp()` / AP bringup (e.g.,
    `x86_bringup_aps`).
*   **Zero `Freeze` bytes on concurrent self-destructing types and no live
    `&Self` across blocking or unlock**:
    *   No shared reference (`&Self`) or lifetime-unified lock guard may remain
        in scope across a thread-blocking call (e.g., `scheduler::block` /
        `block_etc_postamble`) or lock release after which another CPU or thread
        may destroy the object.
    *   On synchronization primitives (`Mutex`, `Event`, `Semaphore`,
        `WaitQueue`) where a non-blocking `&self` transition (e.g.,
        `release(&self)`, `signal(&self)`) lets another CPU immediately acquire,
        release, and destroy the object (`~T` / `Drop`, such as zeroing
        `fbl::Canary` magic) *before* `&self` returns, Stacked/Tree Borrows
        function protectors (`LLVM readonly`) make any bare `Freeze` field in
        `Self` immediate UB. Verify **every** field mutated during init or
        destruction (`Canary` magic, lock-name/spin-tracing storage) is wrapped
        in `UnsafeCell` (zero `Freeze` bytes), and verify `PinnedDrop::drop(self:
        Pin<&mut Self>)` does not violate `# Safety` aliasing claims while
        background threads still hold `&Self`.
    *   For `&self` unlock methods on synchronization primitives (such as
        spinlocks), document in `# Safety` that the backing allocation stays
        live until the call returns, or provide raw-pointer release helpers when
        a lock can guard its own container's destruction.
*   **False contention**: Data structures accessed concurrently across CPUs
    should be structured to minimize false sharing and contention. When a shared
    struct holds multiple independent `(lock, state)` pairs (e.g.,
    per-size-class slabs), check whether pairs straddle or share cache lines.
    Mark the struct `#[repr(C)]` and prefix each pair with
    `crate::arch_rs::CpuAlignMarker` (paired with `zr::static_assert!`
    `align_of` and `offset_of!` checks) to isolate them.
*   **Atomic memory orderings**: When converting existing C++, memory orderings
    must match the C++ original. Any memory ordering weaker than `SeqCst` needs
    a clear justification (note that single-init `swap(true, Ordering::Relaxed)`
    guards with no paired `Release` store should use `Relaxed` rather than
    `Acquire`).
*   **Racy reads/writes of externally modified (userspace/guest/DMA) memory**:
    On memory outside a Rust allocation with no live `&mut` or plain kernel
    writes, use `ptr::read_volatile` instead of `Atomic*::load` when external
    writers may not use same-sized atomics (for kernel threads, synchronize or
    match atomic widths, because volatile is still a data race). Never call
    `Atomic*::from_ptr` on a `*const u8` cast via `.cast_mut()` from `&[u8]`
    (which may live in `.rodata` and lacks write provenance) or over
    uninitialized `MaybeUninit<u8>` buffers; split bidirectional copy helpers
    into directional helpers so atomic/volatile accesses apply only to the RW
    physmap page side while the kernel buffer uses plain `&[u8]` /
    `&mut [MaybeUninit<u8>]`.

## Provenance review

Evaluate changed and interacting code against Rust provenance rules:

*   **No read-only reference round-trips or zero-sized `&OpaqueFacade`
    coercions**: Never convert a `NonNull<T>` or `*mut T` into a shared
    reference `&T` and then cast back to `*const T` / `*mut T` (e.g.,
    `core::ptr::from_ref(x.foo()).cast_mut()`) when the stored pointer can be
    returned directly via `.as_ptr()`. In particular, never auto-dereference
    `Pin<UniquePtr<Facade>>` or `RefPtr<Facade>` wrapping a 0-byte
    `fbl::OpaqueFacade` (`size_of == 0`) to `&Self` and cast
    `from_ref(self).cast_mut()`, which shrinks provenance to `[addr, addr)` (0
    bytes) before C++ accesses non-zero offsets or passes embedded Rust
    subobjects back to Rust under ThinLTO; extract raw pointers directly via
    `UniquePtr::as_ptr` / `RefPtr::as_ptr`.
*   **Tagged-pointer atomics and hardware register provenance exposure**: When
    an atomic state or lock word packs a pointer alongside low-bit state flags
    (e.g., `Thread* | STATE_FLAG_CONTESTED`), type the field as `AtomicPtr<T>`
    (using `.map_addr(...)` to set or mask flags) or `zr::AtomicConstPtr<T>`
    rather than `AtomicUsize`, preserving Strict Provenance without needing
    `core::ptr::with_exposed_provenance`. Conversely, when writing a Rust
    pointer (such as `HOST_RSP` or `HOST_IDTR_BASE`) as an integer into a
    hardware/VMCS register from which the CPU or assembly later restores a
    register and accesses memory directly, use `.expose_provenance() as u64`
    rather than `.addr() as u64`.
*   **`kalloc::Box` is assumed non-aliasing**: Treat every `Box<T>` as unique:
    for `T: Unpin`, moving or passing it asserts unique access to the pointee
    (`T: !Unpin` suppresses unique retags on move for pinned self-referential
    types), and nothing may write through the pointer from `Box::as_ptr`
    (`*const T`) except inside an `UnsafeCell`. Flag writers that use `as_ptr`
    or `cast_mut()` rather than `Box::as_mut_ptr`, and raw pointers to `Unpin`
    pointees kept alive across a move of the `Box`.
*   **Pointer cast hygiene**: Prefer `core::ptr::from_ref(x)` /
    `core::ptr::from_mut(x)` with `.cast::<T>()`, `.cast_const()`,
    `.cast_mut()`, `NonNull::from(&mut slot).cast()` (over
    `NonNull::new_unchecked`),
    `NonZero::new(addr).map(NonNull::with_exposed_provenance)` (for
    syscall-mapped addresses), and `MaybeUninit::as_mut_ptr()` over chained
    `as *const _ as *mut _` casts or `Box::as_ptr(&uninit_box).cast()`. When
    obtaining a mutable pointer to interior-mutable state from `&self`, call
    `.get()` directly on the inner `UnsafeCell` or `zr::OpaqueBytes` field
    rather than casting the outer `&self` via `self as *const _ as *mut _`. For
    logging or formatting function pointers without exposing provenance, prefer
    `(func as *const ()).addr()` over `func as usize`.
*   **No `&'static T` materialization before all writes to a `Freeze` global
    complete**: Returning `&'static T` where `T: Freeze` (contains no
    `UnsafeCell`) promises LLVM and Stacked/Tree Borrows that all bytes of `T`
    are immutable for the entire `'static` lifetime; dropping a local binding
    does **not** end `'static`. Never call a helper that materializes
    `&'static T` during boot initialization if any field of that global is
    written afterward; populate a stack-local `T` and write the global once at
    the end of init, or return `Copy` values via `*STATIC.as_ptr()` /
    `&raw const`.
*   **Complete `Pin::as_mut().project()` writes before deriving raw callback
    pointers**: Never derive a raw pointer for callbacks from `&pinned_box`
    before calling `pinned_box.as_mut().project()`, because `project()` retags
    `Unpin` fields as `Unique` (`&mut`), invalidating pointers previously
    derived from `&Self`. Finish all `as_mut().project()` mutations first, then
    convert to `UniquePtr`/`Box` and obtain the raw pointer via
    `UniquePtr::as_ptr(&val)` (without going through `Deref`).
*   **No `#[derive(Recyclable)]` when concurrent callbacks hold `&Self`**:
    `#[derive(Recyclable)]` invokes `kalloc::Box::from_non_null(ptr)` (forming
    `&mut Self` and popping `SharedReadOnly` tags on `Freeze` fields) *before*
    `PinnedDrop::drop` runs. If `Timer`, IRQ, or `Thread` callbacks may hold
    `&Self` or `&Subfield` until explicitly unregistered, implement
    `unsafe impl Recyclable` manually and cancel/unregister all concurrent
    callbacks through `&Self` or raw pointers *before* calling
    `Box::from_non_null(ptr)`.
*   **`PinnedDrop::drop` subobject provenance and re-entrancy**: When a pinned
    Rust state struct is embedded in a larger C++ object and its
    `PinnedDrop::drop` needs the enclosing object pointer, compute it from the
    whole `self` *before* calling `self.project()`, using `wrapping_byte_sub`
    (e.g.,
    `core::ptr::from_ref(self.as_ref().get_ref()).wrapping_byte_sub(OFFSET)` for
    logging or C++ address use; note that deriving from a shared reference gives
    read-only provenance even over `Self`). Avoid `.sub()` / `.byte_sub()`
    because Rust cannot prove the enclosing C++ allocation's bounds, and the
    derived pointer has no Rust provenance over the enclosing object outside
    `Self` -- only C++ may dereference it. Never call C++ teardown callbacks
    that re-enter the Rust state while projections are live, and never form
    `&Enclosing` (which aliases the `&mut` projections). Omit an explicit
    `canary.assert()` in `drop` only when the body does nothing that depends on
    the state being valid (`Canary::drop` runs only after the `PinnedDrop::drop`
    body returns, when fields are dropped); keep it when mirroring a C++
    destructor that calls `canary_.Assert()` first (as in `VmObject`'s
    `PinnedDrop::drop` in `zircon/kernel/vm/vm_object.rs`) or before teardown or
    FFI calls that touch state.
*   **Borrow lifetimes and function-entry protectors across blocking, unlock,
    deallocation, and rescheduling**:
    *   Apply the zero-`Freeze`-bytes and `&Self` lifetime rules in
        [Concurrency review](#concurrency-review) to every reference
        materialized from raw pointers in FFI trampolines or blocking helpers.
    *   **`&Thread` when liveness is guaranteed**: Forming or holding `&Thread`
        (including across blocking, context switches, or CPU migration) is sound
        whenever liveness is guaranteed -- via an owning handle
        (`ThreadHandle` / `NewThreadHandle`), the current thread (after
        `construct_first_thread` completes and outside final exit teardown), or
        a lifetime-pinning lock such as `Thread::get_list_lock()` -- without
        holding IRQs off or every thread/scheduler lock. Every field of `Thread`
        mutated after publication lives inside `UnsafeCell` (`KCell`,
        `zr::Opaque`) or atomics, and Rust's `UnsafeCell` aliasing rules
        (verified with LLVM IR and Miri under both Stacked Borrows and Tree
        Borrows) permit `&Thread` to coexist with concurrent `&mut` borrows of
        `UnsafeCell`/`KCell` subfields (such as `SchedulerState`,
        `SchedulerQueueState`, `migrate_fn`, or `context_switch_fn`) as long as
        the `&Thread` holder does not access that subfield concurrently. Keeping
        `&Thread` accessors private on handle wrappers remains good
        encapsulation (enforcing handle context checks), not an aliasing
        requirement.
    *   **Non-owning or exiting `&Thread` lifetime across unlock or teardown**:
        Never hold `&Thread` derived from a non-owning raw pointer across an
        unlock, block, or transition after which another CPU could destroy or
        free the `Thread` (e.g., `scheduler::unblock`), and never hold `&Thread`
        to the current thread across final exit teardown (`current_exit`
        unlocking before or via final `reschedule_internal`, after which a
        joiner or DPC can destroy it; `current_get()` is also invalid before
        `construct_first_thread` completes). Teardown (`PinnedDrop::drop` taking
        `Pin<&mut Thread>`, `Canary::drop` writing a bare `Freeze` field) and
        deallocation invalidate live references (even if `canary` were wrapped
        in `UnsafeCell`). Keep `*mut Thread` / `ThreadPtr` across such
        boundaries.
    *   **Split-locked sub-structs with `Freeze` fields (`SchedulerState`)**:
        Never materialize a whole `&T` to a split-locked sub-struct inside
        `UnsafeCell` unless holding every lock needed to exclude concurrent
        writers of its `Freeze` fields, and never materialize `&mut T` unless
        holding every lock needed to exclude concurrent readers and writers of
        every field. `SchedulerState` is wholly `Freeze` and split across
        `Thread::lock` and `queue_lock_` when `Ready` or `Running` (and its
        `profile` may also be read under a blocking wait queue's lock): a whole
        `&SchedulerState` requires excluding all concurrent writers (both
        `Thread::lock` and `queue_lock_` when `Ready` or `Running`; see
        https://fxbug.dev/589641650), and `&mut SchedulerState` requires
        excluding all concurrent readers and writers. Prefer raw field
        projections when holding only a subset of locks. By contrast,
        `SchedulerQueueState` is not split-locked: while a thread is associated
        with a scheduler, `queue_lock_` guards all of its fields together, so
        `Scheduler::remove` validly borrows `&mut SchedulerQueueState` under
        `queue_lock_` alone while stealing, whereas `Thread::lock` alone cannot
        borrow it while associated.
    *   **No new post-publication writes to `Freeze` fields on `Thread`**:
        Preserve the invariant that all fields of `Thread` mutated after
        publication live inside `UnsafeCell` (`KCell`, `zr::Opaque`) or atomics
        (currently only `canary`, `task_state.entry`, and `task_state.arg` are
        bare `Freeze`, written only at construction or destruction).
    *   **`arm64` `current_get()` hot-path alignment (codegen, not soundness)**:
        On `arm64`, `arch_get_current_thread()` proves only 8-byte alignment
        while `Thread` is 16-byte aligned (unlike `x86_64` and `riscv64`, where
        full alignment is already proven), so dereferencing `current_get()` to
        `&Thread` emits an unelided debug alignment check in `lk_debug_level_2`;
        prefer `thread::current_preemption_state()` or raw field accessors
        (e.g., `Thread::lock_ptr(t)`) on hot paths where codegen matters.
