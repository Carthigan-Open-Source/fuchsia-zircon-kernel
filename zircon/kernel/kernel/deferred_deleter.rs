// Copyright 2026 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

//! Unified deferred destruction for reference-counted kernel objects.
//!
//! Kernel threads run on small (8 KiB) stacks, so recursively destroying deep graphs of
//! reference-counted objects (such as nested `ChannelDispatcher` handles, `JobDispatcher` trees, or
//! `VmObject` clone chains) or invoking heavy destructors deep on the call stack risks stack
//! overflow.
//!
//! Designated reference-counted objects embed a single-word [`DeferredDeleteNode`]. Kernel entry
//! points install a [`DeferredDeleteScope`] on the current
//! [`Thread`](crate::kernel::thread::Thread): stack-allocated via [`DeferredDeleteGuard`] or
//! [`enter_raw`] / [`leave_raw`] in Rust and the `OpaqueStorage`-backed `DeferredDeleteScope`
//! wrapper in C++, or, on the syscall path, the root scope embedded in `Thread` itself
//! ([`enter_syscall_root`]). When a designated object's reference count reaches zero:
//!
//! 1. If a [`DeferredDeleteScope`] is active on the current thread, the object is appended to the
//!    tail of that scope's queue in $O(1)$ time without acquiring locks or allocating memory, and
//!    actual destruction is deferred until the kernel stack unwinds back to the outermost
//!    entry-point scope.
//! 2. If no [`DeferredDeleteScope`] is installed on the current thread (for example, on standalone
//!    kernel worker threads, boot initialization, or `k ut` kernel unit tests that assert on
//!    destructor side effects immediately after dropping a `RefPtr`), a temporary scope is
//!    installed on the stack and drained synchronously in a flat iterative loop. This preserves
//!    synchronous destruction semantics outside entry points while still bounding stack usage to
//!    $O(1)$ across arbitrarily deep object chains.

use core::cell::UnsafeCell;
use core::marker::{PhantomData, PhantomPinned};
use core::mem::MaybeUninit;
use core::num::NonZeroUsize;
use core::ptr::{self, NonNull};
use zr::{static_assert, static_assert_size_and_align};

use crate::kernel::thread;
use crate::object::Dispatcher;
use crate::vm::vm_object::VmObject;

static_assert_size_and_align!(
    Option<NonNull<DeferredDeleteScope>>,
    core::mem::size_of::<*mut core::ffi::c_void>(),
    core::mem::align_of::<*mut core::ffi::c_void>()
);

/// Returns a non-null pointer to `current`'s `recursive_object_deletion_list` slot without forming
/// a `&Thread` reference.
///
/// The slot is owned exclusively by the calling thread and remains valid while it executes.
///
/// # Safety
///
/// The caller must ensure `current` points to the calling CPU's initialized, valid, live
/// [`Thread`](thread::Thread) (after `construct_first_thread` / `create_idle_thread` on the
/// calling CPU).
#[inline(always)]
unsafe fn deferred_delete_slot_on(
    current: *mut thread::Thread,
) -> NonNull<Option<NonNull<DeferredDeleteScope>>> {
    debug_assert!(!current.is_null());
    // SAFETY: Caller guarantees `current` points to the calling CPU's valid, live `Thread`.
    // `Thread::recursive_object_deletion_list_ptr` projects its non-null, `*mut c_void`-aligned
    // `UnsafeCell<*mut c_void>` field without forming `&Thread`, and
    // `Option<NonNull<DeferredDeleteScope>>` matches `*mut c_void` in size, alignment
    // (`static_assert_size_and_align!` above), and null representation (`None` == null).
    unsafe {
        let slot = thread::Thread::recursive_object_deletion_list_ptr(current)
            .cast::<Option<NonNull<DeferredDeleteScope>>>();
        NonNull::new_unchecked(slot)
    }
}

/// Returns a non-null pointer to the calling thread's `recursive_object_deletion_list` slot
/// without forming a `&Thread` reference.
///
/// The slot is owned exclusively by the calling thread and remains valid while it executes.
///
/// # Safety
///
/// The caller must ensure the calling CPU's current `Thread` pointer has been initialized to a
/// valid, live [`Thread`](thread::Thread) (after `construct_first_thread` / `create_idle_thread` on
/// the calling CPU).
#[inline]
unsafe fn current_deferred_delete_slot() -> NonNull<Option<NonNull<DeferredDeleteScope>>> {
    // SAFETY: Caller guarantees the calling CPU's current `Thread` pointer is initialized and live.
    unsafe { deferred_delete_slot_on(thread::current_get()) }
}

/// Returns `true` if the calling thread currently has an installed [`DeferredDeleteScope`].
///
/// # Safety
///
/// The caller must ensure the calling CPU's current `Thread` pointer has been initialized to a
/// valid, live [`Thread`](thread::Thread) (after `construct_first_thread` / `create_idle_thread`
/// on the calling CPU).
#[inline]
pub(crate) unsafe fn has_active_scope() -> bool {
    // SAFETY: Caller guarantees the calling CPU's current `Thread` pointer is initialized and live.
    unsafe { current_deferred_delete_slot().read().is_some() }
}

/// Upper bound on the number of objects destroyed in a single drain pass before triggering a debug
/// assertion to diagnose a reference-counting or re-queuing bug.
///
/// Sized well above `MAX_HANDLE_COUNT` (`256 * 1024` handles in `object/handle.rs`, where closing a
/// full handle table or tearing down deep `VmObject` clone / `JobDispatcher` trees can destroy
/// multiple objects per handle) while still catching unbounded re-queuing loops promptly.
const MAX_DEFERRED_DELETIONS: usize = 16 * 1024 * 1024;

/// Low-bit mask encoding [`DeferredDeleteKind`] inside 8-byte-aligned object pointers.
const TAG_MASK: usize = 0b11;

/// Minimum alignment mask verified on every enqueued object pointer.
const ALIGN_MASK: usize = 0b111;

/// Non-null object pointer with [`DeferredDeleteKind`] packed into its low two bits.
///
/// # Safety Invariant
///
/// Every queued `TaggedEntry` (other than [`UNQUEUED`] inside an unqueued [`DeferredDeleteNode`])
/// was formed by ORing a valid active `DeferredDeleteKind` discriminant (within [`TAG_MASK`]) into
/// the low two bits of a non-null, at-least-8-byte-aligned (`addr & ALIGN_MASK == 0`) pointer to a
/// live, uniquely owned (`refcount == 0`) object of the concrete type identified by that tag.
///
/// For [`DeferredDeleteKind::Dispatcher`] the pointer is the offset-0 `Dispatcher` address of a
/// concrete C++ dispatcher allocation (whose provenance was exposed by `rust_dispatcher_init`).
///
/// For [`DeferredDeleteKind::VmObject`] the pointer is the offset-0 `VmObject` base-subobject
/// pointer of a live, initialized heap-allocated `VmObjectPaged` or `VmObjectPhysical` (allocated
/// via `allocate_exposed`), and any concurrent accesses prior to subtype destructor unlinking use
/// only shared references and synchronized interior-mutable fields without mutating immutable
/// fields (`options`, `canary`, `VmObjectPaged` immutable fields/padding, or `VmObjectPhysical`
/// immutable `size`, `base`, `is_slice`, `parent_user_id`, and padding) or calling `AddRef`.
type TaggedEntry = NonNull<u8>;

/// Sentinel stored in [`DeferredDeleteNode::next`] in debug builds whenever a node is *not* linked
/// in a scope (and used as the initial value of [`DeferredDeleteNode::new`]).
///
/// Because valid queued values are either `None` (`0`, when at the tail of a scope) or an
/// 8-byte-aligned pointer ORed with a 2-bit [`DeferredDeleteKind`] (so bit 2 is always `0`),
/// `usize::MAX` (low 3 bits `0b111`) is disjoint from every valid queued value.
///
/// Release builds skip resetting `next` to `UNQUEUED` on pop in [`DeferredDeleteNode::take_next`],
/// since `UNQUEUED` is only checked by `debug_assert!`s and the object is immediately destroyed.
const UNQUEUED: Option<TaggedEntry> = Some(NonNull::without_provenance(NonZeroUsize::MAX));

/// Tag stored in the low two bits of a queued object pointer to dispatch destruction without
/// adding a vtable or function pointer to [`DeferredDeleteNode`].
#[repr(usize)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum DeferredDeleteKind {
    /// Concrete C++ dispatcher object whose offset-0 `Dispatcher` is queued and destroyed by
    /// `DispatcherKind` via [`Dispatcher::destroy_deferred`].
    Dispatcher = 0,
    /// `VmObject` (`VmObjectPaged` or `VmObjectPhysical`) destroyed via
    /// [`VmObject::destroy_deferred`].
    VmObject = 1,
    /// Unit-test `Recyclable` object destroyed via `TestDeferredHeader::destroy`.
    #[cfg(ktest)]
    TestObject = 2,
}

static_assert!((TAG_MASK & !ALIGN_MASK) == 0);
static_assert!((TAG_MASK & (1 << 2)) == 0);
static_assert!((usize::MAX & (ALIGN_MASK & !TAG_MASK)) != 0);
static_assert!((DeferredDeleteKind::Dispatcher as usize) <= TAG_MASK);
static_assert!((DeferredDeleteKind::VmObject as usize) <= TAG_MASK);
#[cfg(ktest)]
static_assert!((DeferredDeleteKind::TestObject as usize) <= TAG_MASK);
static_assert!(core::mem::align_of::<Dispatcher>() > ALIGN_MASK);
static_assert!(core::mem::align_of::<VmObject>() > ALIGN_MASK);
#[cfg(ktest)]
static_assert!(core::mem::align_of::<TestDeferredHeader>() > ALIGN_MASK);

/// Singly-linked list node embedded in reference-counted objects that participate in deferred
/// destruction.
///
/// A node must be unqueued (not linked in any [`DeferredDeleteScope`], with `next == UNQUEUED` in
/// debug builds) when dropped.
///
/// The C++ `DeferredDeleteNode` class in `zircon/kernel/include/kernel/deferred_deleter.h` reserves
/// `OpaqueStorage` of the same size and alignment and forwards construction and destruction to
/// [`rust_deferred_delete_node_init`] and [`rust_deferred_delete_node_destroy`].
#[repr(C)]
pub struct DeferredDeleteNode {
    next: UnsafeCell<Option<TaggedEntry>>,
    /// Makes `DeferredDeleteNode` `!Unpin` (`Unpin` is an auto trait, so `PhantomData<T>`
    /// propagates `!Unpin`) while keeping it FFI-safe (`improper_ctypes` rejects a bare
    /// `PhantomPinned`).
    _pin: PhantomData<PhantomPinned>,
}

static_assert_size_and_align!(DeferredDeleteNode, 8, 8);

impl DeferredDeleteNode {
    /// Creates a new unqueued [`DeferredDeleteNode`].
    #[inline]
    pub const fn new() -> Self {
        Self { next: UnsafeCell::new(UNQUEUED), _pin: PhantomData }
    }

    /// Marks `node` as the tail of a scope (`next = None`), returning a pointer to its `next` slot
    /// and asserting in debug builds that it was not already queued.
    ///
    /// # Safety
    ///
    /// The caller must ensure `node` points to a valid, exclusively owned [`DeferredDeleteNode`]
    /// that is currently `UNQUEUED`.
    #[inline]
    unsafe fn mark_queued_tail(node: NonNull<Self>) -> NonNull<Option<TaggedEntry>> {
        // SAFETY: Caller guarantees `node` points to a valid, exclusively owned
        // `DeferredDeleteNode`, so its `next` field pointer is in-bounds and non-null.
        let next_slot = unsafe {
            NonNull::new_unchecked(UnsafeCell::raw_get(&raw const (*node.as_ptr()).next))
        };
        // `debug_assert!(a == b)` rather than `debug_assert_eq!` keeps this inline helper from
        // materializing `Debug`-formatted operands (and a SafeStack frame) on the enqueue path.
        debug_assert!(
            // SAFETY: `next_slot` points to the initialized `next` field of `node`.
            unsafe { next_slot.read() } == UNQUEUED,
            "DeferredDeleteNode double-enqueued for deferred deletion",
        );
        // SAFETY: `next_slot` is valid for writes.
        unsafe { next_slot.write(None) };
        next_slot
    }

    /// Removes `node` from the head of a scope, resetting `next` to `UNQUEUED` in debug builds and
    /// returning the successor tagged entry (or `None` if `node` was the tail).
    ///
    /// Release builds only read `next` because `UNQUEUED` is only inspected by `debug_assert!`s
    /// and the owning object is destroyed immediately after unlinking.
    ///
    /// # Safety
    ///
    /// The caller must ensure `node` points to a valid [`DeferredDeleteNode`] currently at the head
    /// of the active [`DeferredDeleteScope`].
    #[inline]
    unsafe fn take_next(node: NonNull<Self>) -> Option<TaggedEntry> {
        // SAFETY: Caller guarantees `node` is valid and exclusively owned by the draining thread.
        let next_slot = unsafe { UnsafeCell::raw_get(&raw const (*node.as_ptr()).next) };
        // Debug builds reset `next` to `UNQUEUED` so `Drop::drop` and `mark_queued_tail` catch
        // drop-while-queued or double-enqueue bugs via `debug_assert!`. Release builds skip this
        // write right before destroying the object; both paths return the same successor entry on
        // valid inputs because release builds never read `next` again after unlinking, and differ
        // only by omitting the debug sentinel check on invalid re-enqueue/drop.
        let next = if cfg!(debug_assertions) {
            // SAFETY: `next_slot` is valid for reads and writes.
            unsafe { ptr::replace(next_slot, UNQUEUED) }
        } else {
            // SAFETY: `next_slot` is valid for reads.
            unsafe { next_slot.read() }
        };
        debug_assert!(next != UNQUEUED, "popped unqueued DeferredDeleteNode");
        next
    }
}

// SAFETY: An unqueued `DeferredDeleteNode` (not linked in any `DeferredDeleteScope`) holds no
// thread-local state and can be moved or owned across threads with its enclosing reference-counted
// object; once queued at `refcount == 0`, it is exclusively owned by the enqueuing/draining
// thread's `DeferredDeleteScope` until `take_next` unlinks it (and resets it to `UNQUEUED` in
// debug builds) prior to destruction.
unsafe impl Send for DeferredDeleteNode {}

// SAFETY: `DeferredDeleteNode` exposes no safe `&self` accessors to `next`. `next` is read or
// mutated only under exclusive ownership -- either after `RefCounted::release_raw`'s
// `Release`/`Acquire` `1 -> 0` synchronization when enqueuing and draining, or via `&mut self` in
// `Drop::drop`.
unsafe impl Sync for DeferredDeleteNode {}

impl Default for DeferredDeleteNode {
    #[inline]
    fn default() -> Self {
        Self::new()
    }
}

impl Drop for DeferredDeleteNode {
    #[inline]
    fn drop(&mut self) {
        debug_assert!(
            *self.next.get_mut() == UNQUEUED,
            "DeferredDeleteNode dropped while still queued",
        );
    }
}

/// Stack-allocated FIFO deferred-destruction scope registered on
/// [`Thread`](crate::kernel::thread::Thread) at kernel entry points.
///
/// The C++ `DeferredDeleteScope` class in `zircon/kernel/include/kernel/deferred_deleter.h`
/// reserves `OpaqueStorage` of the same size and alignment so C++ functions can place a scope on
/// the stack, forwarding entry and exit to [`rust_deferred_delete_scope_enter`] and
/// [`rust_deferred_delete_scope_leave`].
///
/// Layout invariants:
///
/// - When installed as the outermost scope on the current thread:
///   - `head` holds `Some(entry)` for the first queued object, or `None` when the queue is empty.
///   - `tail` is `Some(slot)`: it points to `self.head` when empty, or to the tail node's `next`
///     field when non-empty, giving $O(1)$ FIFO append.
/// - When nested inside an already-active outer scope (or after being detached):
///   - Both `head` and `tail` are `None`.
///
/// The `Thread`-embedded syscall root scope ([`enter_syscall_root`]) is the one exception: it is
/// never nested, so after [`try_leave_empty_syscall_root`] or [`drain_and_leave_syscall_root`]
/// detaches it, `tail` keeps its stale `Some(&head)` value. Nothing reads the root scope while it
/// is detached, and the next [`enter_syscall_root`] rewrites both fields.
#[repr(C)]
pub struct DeferredDeleteScope {
    head: UnsafeCell<Option<TaggedEntry>>,
    tail: UnsafeCell<Option<NonNull<Option<TaggedEntry>>>>,
    /// Makes `DeferredDeleteScope` `!Unpin` (`Unpin` is an auto trait, so `PhantomData<T>`
    /// propagates `!Unpin`) while keeping it FFI-safe (`improper_ctypes` rejects a bare
    /// `PhantomPinned`).
    _pin: PhantomData<PhantomPinned>,
}

static_assert_size_and_align!(DeferredDeleteScope, 16, 8);
static_assert!(!core::mem::needs_drop::<MaybeUninit<DeferredDeleteScope>>());

/// Compile-time check that `$t` does not implement `$trait`.
///
/// If `$t` implemented `$trait`, `<$t as AmbiguousIfImpl<_>>::VALID` would be ambiguous between the
/// blanket `AmbiguousIfImpl<()>` impl and `AmbiguousIfImpl<Invalid>`, failing compilation.
macro_rules! static_assert_not_impl {
    ($t:ty: $($trait:tt)+) => {
        const _: () = {
            trait AmbiguousIfImpl<A> {
                const VALID: () = ();
            }
            impl<T: ?Sized> AmbiguousIfImpl<()> for T {}
            struct Invalid;
            impl<T: ?Sized + $($trait)+> AmbiguousIfImpl<Invalid> for T {}
            let () = <$t as AmbiguousIfImpl<_>>::VALID;
        };
    };
}

const _: () = {
    const fn assert_send_sync<T: Send + Sync>() {}
    let _ = assert_send_sync::<DeferredDeleteNode>;
};
static_assert_not_impl!(DeferredDeleteNode: Unpin);
static_assert_not_impl!(DeferredDeleteScope: Unpin);
static_assert_not_impl!(DeferredDeleteScope: Send);
static_assert_not_impl!(DeferredDeleteScope: Sync);

impl DeferredDeleteScope {
    /// Returns a non-null pointer to `scope`'s `head` slot without forming a reference to `scope`.
    ///
    /// # Safety
    ///
    /// The caller must ensure `scope` points to a live (possibly uninitialized)
    /// `DeferredDeleteScope` allocation.
    #[inline]
    unsafe fn head_slot(scope: NonNull<Self>) -> NonNull<Option<TaggedEntry>> {
        // SAFETY: Caller guarantees `scope` points to a live `DeferredDeleteScope` allocation, so
        // its `head` field pointer is in-bounds and non-null.
        unsafe { NonNull::new_unchecked(UnsafeCell::raw_get(&raw const (*scope.as_ptr()).head)) }
    }

    /// Returns a non-null pointer to `scope`'s `tail` slot without forming a reference to `scope`.
    ///
    /// # Safety
    ///
    /// The caller must ensure `scope` points to a live (possibly uninitialized)
    /// `DeferredDeleteScope` allocation.
    #[inline]
    unsafe fn tail_slot(scope: NonNull<Self>) -> NonNull<Option<NonNull<Option<TaggedEntry>>>> {
        // SAFETY: Caller guarantees `scope` points to a live `DeferredDeleteScope` allocation, so
        // its `tail` field pointer is in-bounds and non-null.
        unsafe { NonNull::new_unchecked(UnsafeCell::raw_get(&raw const (*scope.as_ptr()).tail)) }
    }
}

/// RAII guard over a caller-allocated `MaybeUninit<DeferredDeleteScope>` that calls [`leave_raw`]
/// when dropped without holding a live `&mut` reference across the guard's lifetime or [`Drop`].
///
/// `PhantomData<&'a mut MaybeUninit<DeferredDeleteScope>>` adds zero size and emits no `&mut`
/// retag or function-entry protector in [`Drop::drop`], so transitive destructors invoked during
/// [`leave_raw`] may soundly load the scope pointer from `Thread::recursive_object_deletion_list`
/// and mutate `head` / `tail` under Stacked Borrows and Tree Borrows while Rust's borrow checker
/// statically enforces alignment, writability, reverse drop order, and absence of aliasing `&` or
/// `&mut` references to the `MaybeUninit<DeferredDeleteScope>` storage while active.
#[must_use = "if unused, the DeferredDeleteScope is immediately left instead of staying active"]
pub struct DeferredDeleteGuard<'a>(
    NonNull<DeferredDeleteScope>,
    PhantomData<&'a mut MaybeUninit<DeferredDeleteScope>>,
);

static_assert_size_and_align!(DeferredDeleteGuard<'static>, 8, 8);
static_assert_not_impl!(DeferredDeleteGuard<'static>: Send);
static_assert_not_impl!(DeferredDeleteGuard<'static>: Sync);

impl<'a> DeferredDeleteGuard<'a> {
    /// Initializes `scope` via [`enter_raw`] and returns an RAII guard whose [`Drop`] calls
    /// [`leave_raw`].
    ///
    /// # Safety
    ///
    /// The caller must ensure:
    ///
    /// * `scope` is not already active on any thread (for example via [`enter_raw`] or
    ///   [`rust_deferred_delete_scope_enter`]).
    /// * The returned [`DeferredDeleteGuard`] is dropped (not leaked via [`core::mem::forget`] or
    ///   otherwise) before `scope` is deallocated, reused, or referenced, unless `scope` has
    ///   already been detached via `detach_empty_on` or `drain_and_detach_current` on a
    ///   non-returning stack transition that never subsequently drops the guard.
    /// * The calling CPU's current `Thread` pointer is initialized (after `construct_first_thread`
    ///   / `create_idle_thread`) in blockable thread context (`!blocking_disallowed()`).
    /// * When the returned guard is dropped: unless `scope` was nested or already detached, the
    ///   caller is on the same thread in blockable thread context (`!blocking_disallowed()`), no
    ///   inner operation currently executing on this thread relies on `scope` remaining active
    ///   (even if `scope` is currently empty), and if `scope` contains any queued objects,
    ///   interrupts are enabled (once the scheduler is active on the calling CPU) and no
    ///   spinlocks, `ChainLockTransaction`, or locks conflicting with queued object destructors
    ///   are held.
    #[inline]
    pub unsafe fn enter(scope: &'a mut MaybeUninit<DeferredDeleteScope>) -> Self {
        let scope = NonNull::from_mut(scope).cast::<DeferredDeleteScope>();
        // SAFETY: `scope` is derived from an exclusive `&'a mut MaybeUninit<DeferredDeleteScope>`
        // (guaranteeing 8-byte alignment, writability for `size_of::<DeferredDeleteScope>()` bytes,
        // and no aliasing `&` or `&mut` references while the returned guard borrows `'a`), and the
        // caller upholds the non-reentrancy, drop-before-deallocation, initialized-`Thread`, and
        // blockable-context preconditions required by `enter_raw`. `Self::drop` invokes
        // `leave_raw(scope)`.
        unsafe { enter_raw(scope) };
        Self(scope, PhantomData)
    }
}

impl Drop for DeferredDeleteGuard<'_> {
    #[inline]
    fn drop(&mut self) {
        // SAFETY: Upholds the `leave_raw` preconditions. `DeferredDeleteGuard::enter` initialized
        // `self.0` with `enter_raw` on the current thread, and the `'a` borrow in `PhantomData`
        // keeps the backing `MaybeUninit<DeferredDeleteScope>` live at its address, unmodified
        // outside deferred-deleter operations, and unaliased until `drop` completes. The last
        // precondition of `enter` supplies the rest: unless the scope was nested or already
        // detached (`detach_empty_on` / `drain_and_detach_current`), the guard is dropped on the
        // same thread in blockable thread context with no inner operation relying on `self.0`
        // remaining active (even if empty), and with interrupts enabled (once the scheduler is
        // active on the calling CPU) and no spinlocks, `ChainLockTransaction`, or locks
        // conflicting with queued object destructors held if any objects are queued.
        unsafe { leave_raw(self.0) };
    }
}

/// Initializes `scope` in place and installs it on the current thread if no outer scope is active.
///
/// # Safety
///
/// The caller must ensure:
///
/// * `scope` is 8-byte aligned, writable for `size_of::<DeferredDeleteScope>()` bytes, not already
///   active on the current thread (or any other thread), and remains live at that fixed stack
///   address, unmodified outside deferred-deleter operations and without any Rust reference (`&` or
///   `&mut`) to `scope` or its backing storage, until the matching [`leave_raw`] call completes
///   (or, if [`leave_raw`] is skipped on a non-returning stack transition after detaching `scope`
///   via `detach_empty_on` or `drain_and_detach_current`, until that detach call completes).
/// * [`leave_raw`] is called on `scope` (not skipped or leaked) before `scope` is deallocated,
///   reused, or referenced, unless `scope` has already been detached via `detach_empty_on` or
///   `drain_and_detach_current` on a non-returning stack transition that never subsequently calls
///   [`leave_raw`] on `scope`.
/// * The calling CPU's current `Thread` pointer is initialized (after `construct_first_thread` /
///   `create_idle_thread`) in blockable thread context (`!blocking_disallowed()`).
#[inline]
pub unsafe fn enter_raw(scope: NonNull<DeferredDeleteScope>) {
    debug_assert!(!crate::arch_rs::blocking_disallowed());
    // SAFETY: Caller guarantees `scope` points to a valid `DeferredDeleteScope` allocation.
    let head_slot = unsafe { DeferredDeleteScope::head_slot(scope) };
    // SAFETY: Caller guarantees `scope` points to a valid `DeferredDeleteScope` allocation.
    let tail_slot = unsafe { DeferredDeleteScope::tail_slot(scope) };
    // SAFETY: Caller guarantees `scope` is writable without conflicting accesses.
    unsafe { head_slot.write(None) };

    // SAFETY: Caller guarantees the current `Thread` pointer is initialized on this CPU.
    let thread_slot = unsafe { current_deferred_delete_slot() };
    // SAFETY: `thread_slot` points to the calling thread's initialized slot.
    if let Some(active) = unsafe { thread_slot.read() } {
        // Nested inside an already-active outer scope: mark inactive.
        core::hint::cold_path();
        debug_assert!(
            active != scope,
            "DeferredDeleteScope re-entered while already active on current thread",
        );
        // SAFETY: `tail_slot` is valid for writes on `scope`.
        unsafe { tail_slot.write(None) };
    } else {
        // SAFETY: `tail_slot` and `thread_slot` are valid for writes on the current thread.
        unsafe {
            tail_slot.write(Some(head_slot));
            thread_slot.write(Some(scope));
        }
    }
}

/// Drains any objects queued on `scope` (if `scope` was installed as the outermost scope) and
/// detaches `scope` from the current thread.
///
/// # Safety
///
/// The caller must ensure:
///
/// * `scope` was initialized by [`enter_raw`] on the current thread, has not been modified outside
///   deferred-deleter operations since, and remains live at that fixed address without any aliasing
///   Rust reference (`&` or `&mut`) for the duration of this call.
/// * Unless `scope` was nested or already detached via `detach_empty_on` or
///   `drain_and_detach_current`, the caller is on the same thread in blockable thread context
///   (`!blocking_disallowed()`), and no inner operation currently executing on this thread relies
///   on `scope` remaining active (even if `scope` is currently empty).
/// * If `scope` contains any queued objects, interrupts are enabled (once the scheduler is active
///   on the calling CPU) and no spinlocks, `ChainLockTransaction`, or locks conflicting with queued
///   object destructors are held.
#[inline]
pub unsafe fn leave_raw(scope: NonNull<DeferredDeleteScope>) {
    // SAFETY: By this function's first precondition `scope` is a live, initialized, unaliased
    // `DeferredDeleteScope`.
    let tail_slot = unsafe { DeferredDeleteScope::tail_slot(scope) };
    // SAFETY: `tail_slot` is initialized and owned by the current thread.
    if unsafe { tail_slot.read() }.is_none() {
        // Nested scope or already detached via `detach_empty_on` / `drain_and_detach_current`.
        core::hint::cold_path();
        return;
    }

    debug_assert!(!crate::arch_rs::blocking_disallowed());

    // SAFETY: `scope` is initialized and unaliased.
    let head_slot = unsafe { DeferredDeleteScope::head_slot(scope) };
    // SAFETY: `head_slot` is initialized and owned by the current thread.
    if let Some(first_entry) = unsafe { head_slot.read() } {
        core::hint::cold_path();
        // SAFETY: `enter_raw` installed `scope` on the calling thread (so its current `Thread`
        // pointer is initialized), `scope` is non-empty with `first_entry` at its head and
        // unaliased (`&`/`&mut`), and caller upholds the blockable thread-context, interrupt, and
        // lock preconditions.
        unsafe { drain_and_detach_installed(scope, first_entry) };
        return;
    }

    // Fast path: installed and empty.
    // SAFETY: `enter_raw` installed `scope` in the current thread's slot, caller guarantees
    // same-thread blockable context without aliasing references, and `head_slot.read()` was `None`
    // above.
    unsafe {
        let thread_slot = current_deferred_delete_slot();
        detach_installed_empty(scope, thread_slot);
    }
}

/// Unlinks `scope` from `thread_slot` and clears `scope.tail` after asserting in debug builds that
/// `scope` is currently installed on `thread_slot` and holds no queued entries.
///
/// `thread_slot` is cleared first, so it never points to a scope whose `tail` is `None`: a scope
/// reachable through `thread_slot` always satisfies the installed-scope layout invariant
/// documented on [`DeferredDeleteScope`].
///
/// # Safety
///
/// The caller must ensure `scope` is currently installed as the active [`DeferredDeleteScope`] in
/// the calling thread's `thread_slot` without aliasing Rust references, and `scope` is empty
/// (`head` is `None`).
#[inline]
unsafe fn detach_installed_empty(
    scope: NonNull<DeferredDeleteScope>,
    thread_slot: NonNull<Option<NonNull<DeferredDeleteScope>>>,
) {
    // SAFETY: Caller guarantees `scope` and `thread_slot` are valid, unaliased, and owned by the
    // calling thread. `Option<NonNull<DeferredDeleteScope>>` has the same layout and bit
    // representation as `*mut DeferredDeleteScope` via the null-pointer optimization, so comparing
    // raw pointers checks `Some(scope)` without extra branches in debug builds.
    unsafe {
        let head_slot = DeferredDeleteScope::head_slot(scope);
        let tail_slot = DeferredDeleteScope::tail_slot(scope);
        debug_assert!(
            thread_slot.cast::<*mut DeferredDeleteScope>().read() == scope.as_ptr(),
            "detaching a DeferredDeleteScope that is not installed on the current thread",
        );
        debug_assert!(head_slot.read().is_none(), "detaching non-empty DeferredDeleteScope");
        // Unpublish `scope` before invalidating its `tail`.
        thread_slot.write(None);
        tail_slot.write(None);
    }
}

/// Returns the calling thread pointer together with its `Thread`-embedded syscall root scope
/// storage and active-scope slot, without forming a `&Thread`.
///
/// All pointers are derived from a single [`thread::current_get`] load.
///
/// # Safety
///
/// The caller must ensure the calling CPU's current `Thread` pointer has been initialized to a
/// valid, live [`Thread`](thread::Thread) (after `construct_first_thread` / `create_idle_thread` on
/// the calling CPU).
#[inline(always)]
unsafe fn current_syscall_root() -> (
    *mut thread::Thread,
    NonNull<DeferredDeleteScope>,
    NonNull<Option<NonNull<DeferredDeleteScope>>>,
) {
    let current = thread::current_get();
    debug_assert!(!current.is_null());
    // SAFETY: Caller guarantees `current` points to the calling CPU's valid, live `Thread`, so both
    // field projections are in-bounds and non-null, and neither forms a `&Thread`.
    unsafe {
        let scope =
            NonNull::new_unchecked(thread::Thread::syscall_deferred_delete_scope_ptr(current));
        let thread_slot = deferred_delete_slot_on(current);
        (current, scope, thread_slot)
    }
}

/// Installs the calling thread's `Thread`-embedded root [`DeferredDeleteScope`] for the duration of
/// a syscall and returns the calling thread pointer.
///
/// Returning `current` lets `do_syscall_pre` derive the current user thread and process without a
/// second per-CPU current-thread load.
///
/// Root-only counterpart of [`enter_raw`] for the syscall path, where no scope can already be
/// active: user mode is only entered with no scope installed, and a thread cannot nest syscalls.
/// The nesting check of [`enter_raw`] is therefore only a `debug_assert!` here. Keeping the scope
/// in `Thread` rather than on the `#[inline(always)]` `do_syscall` frame also keeps every
/// `wrapper_*` function free of an address-escaping stack local, which would force a SafeStack
/// unsafe-stack frame on x86-64 and defeat the tail call into `do_syscall_post`.
///
/// # Safety
///
/// The caller must ensure:
///
/// * The calling CPU's current `Thread` pointer is initialized (after `construct_first_thread` /
///   `create_idle_thread`) in blockable thread context (`!blocking_disallowed()`), and no Rust
///   reference (`&` or `&mut`) aliases the current `Thread`'s embedded syscall root scope.
/// * No [`DeferredDeleteScope`] is active on the calling thread.
/// * Before the thread returns to user mode the scope is either left via
///   [`try_leave_empty_syscall_root`] (followed by [`drain_and_leave_syscall_root`] if that returns
///   `Err`) or detached via [`detach_empty_on`] / [`drain_and_detach_current`] on a non-returning
///   stack transition.
#[inline(always)]
pub(crate) unsafe fn enter_syscall_root() -> *mut thread::Thread {
    debug_assert!(!crate::arch_rs::blocking_disallowed());
    // SAFETY: Caller guarantees the current `Thread` pointer is initialized on this CPU.
    let (current, scope, thread_slot) = unsafe { current_syscall_root() };
    debug_assert!(
        // SAFETY: `thread_slot` points to the calling thread's initialized slot.
        unsafe { thread_slot.read() }.is_none(),
        "syscall entered while a DeferredDeleteScope is already active on current thread",
    );
    // SAFETY: `scope` is the calling thread's embedded root scope storage, which only the calling
    // thread accesses and which the caller guarantees is unaliased and not active, and
    // `thread_slot` is valid for writes on the current thread.
    unsafe {
        let head_slot = DeferredDeleteScope::head_slot(scope);
        head_slot.write(None);
        DeferredDeleteScope::tail_slot(scope).write(Some(head_slot));
        thread_slot.write(Some(scope));
    }
    current
}

/// Non-empty syscall root scope state returned by [`try_leave_empty_syscall_root`] for the
/// out-of-line [`drain_and_leave_syscall_root`] path.
///
/// Carries the already-loaded current [`Thread`](thread::Thread) pointer and first queued entry so
/// the drain path avoids re-reading the per-CPU current-thread pointer and re-checking `head`.
#[must_use = "must be passed to drain_and_leave_syscall_root to drain and detach the scope"]
pub(crate) struct SyscallRootPending {
    current: *mut thread::Thread,
    first_entry: TaggedEntry,
}

/// Detaches the calling thread's syscall root scope if it holds no queued objects.
///
/// Returns `Ok(current)` once the empty scope has been detached, allowing the caller to reuse the
/// current thread pointer without a second per-CPU load. Returns `Err(pending)`, leaving the scope
/// installed, if objects are queued; the caller must then pass `pending` to
/// [`drain_and_leave_syscall_root`]. The split lets the caller keep the drain loop (and the
/// register spills it needs) out of its hot path while forwarding `current` and the first queued
/// entry in caller-saved registers.
///
/// Root-only counterpart of [`leave_raw`]: the syscall scope is never nested and is never detached
/// before the syscall returns (the detaches in `restricted_enter` and on thread exit do not
/// return), so the nested-or-detached check of [`leave_raw`] is only a `debug_assert!` here. Only
/// the thread's active-scope slot is cleared; see [`DeferredDeleteScope`] for the stale `tail`.
///
/// # Safety
///
/// The caller must ensure [`enter_syscall_root`] installed the root scope on the calling thread
/// during the current syscall, it is still installed, no Rust reference (`&` or `&mut`) aliases
/// it, no inner operation currently executing on this thread relies on it remaining active, and
/// the calling thread is in blockable thread context (`!blocking_disallowed()`).
#[inline(always)]
pub(crate) unsafe fn try_leave_empty_syscall_root()
-> Result<*mut thread::Thread, SyscallRootPending> {
    debug_assert!(!crate::arch_rs::blocking_disallowed());
    // SAFETY: Caller guarantees the current `Thread` pointer is initialized on this CPU.
    let (current, scope, thread_slot) = unsafe { current_syscall_root() };
    // SAFETY: Caller guarantees `scope` was initialized by `enter_syscall_root` and is still the
    // calling thread's installed, unaliased scope, so `head`, `tail`, and `thread_slot` are
    // initialized and owned by the calling thread. `Option<NonNull<DeferredDeleteScope>>` has the
    // same layout and bit representation as `*mut DeferredDeleteScope` via the null-pointer
    // optimization, so comparing raw pointers checks `Some(scope)` directly.
    unsafe {
        debug_assert!(
            thread_slot.cast::<*mut DeferredDeleteScope>().read() == scope.as_ptr(),
            "syscall root DeferredDeleteScope detached before syscall return",
        );
        debug_assert!(DeferredDeleteScope::tail_slot(scope).read().is_some());
        if let Some(first_entry) = DeferredDeleteScope::head_slot(scope).read() {
            core::hint::cold_path();
            return Err(SyscallRootPending { current, first_entry });
        }
        thread_slot.write(None);
    }
    Ok(current)
}

/// Drains the objects queued on the calling thread's syscall root scope, detaches it, and returns
/// the calling thread pointer.
///
/// Marked `#[inline(always)]` so the syscall postamble's out-of-line slow path
/// (`do_syscall_post_drain`) flattens the drain loop, root-scope detach, and syscall exit into a
/// single frame with no extra per-CPU thread loads. Only `thread_slot` is cleared on detach; see
/// [`DeferredDeleteScope`] for the stale `tail`.
///
/// # Safety
///
/// The caller must ensure:
///
/// * `pending` was just returned by [`try_leave_empty_syscall_root`] on the calling thread with no
///   intervening deferred-deleter operations, so the root scope is still installed with its first
///   entry at `head` and no aliasing Rust reference (`&` or `&mut`).
/// * The calling thread is in blockable thread context (`!blocking_disallowed()`), with interrupts
///   enabled (once the scheduler is active on the calling CPU), and with no spinlocks,
///   `ChainLockTransaction`, or locks conflicting with queued object destructors held.
#[inline(always)]
pub(crate) unsafe fn drain_and_leave_syscall_root(
    pending: SyscallRootPending,
) -> *mut thread::Thread {
    let SyscallRootPending { current, first_entry } = pending;
    debug_assert!(current == thread::current_get());
    debug_assert!(!current.is_null());
    // SAFETY: Caller guarantees `current` is the calling CPU's valid, live `Thread` returned by
    // `try_leave_empty_syscall_root`, so both field projections are in-bounds and non-null, and
    // neither forms a `&Thread`.
    let (scope, thread_slot) = unsafe {
        let scope =
            NonNull::new_unchecked(thread::Thread::syscall_deferred_delete_scope_ptr(current));
        let thread_slot = deferred_delete_slot_on(current);
        (scope, thread_slot)
    };
    // SAFETY: Caller guarantees `current` is the calling CPU's initialized, valid, live `Thread`
    // in blockable thread context, `scope` is installed as the outermost scope on the calling
    // thread with `first_entry` at its head and no aliasing Rust references (`&` or `&mut`), and
    // interrupts are enabled (once the scheduler is active on the calling CPU) with no spinlocks,
    // `ChainLockTransaction`, or conflicting locks held.
    unsafe { drain_scope_from_first(current, scope, first_entry) };
    // SAFETY: `drain_scope_from_first` leaves `scope` installed in `thread_slot` and returns once
    // `head` is `None`. Only `thread_slot` is cleared; the syscall root scope is never nested and
    // is re-initialized on the next `enter_syscall_root`.
    unsafe {
        debug_assert!(
            thread_slot.cast::<*mut DeferredDeleteScope>().read() == scope.as_ptr(),
            "syscall root DeferredDeleteScope detached during drain",
        );
        debug_assert!(
            DeferredDeleteScope::head_slot(scope).read().is_none(),
            "detaching non-empty DeferredDeleteScope",
        );
        thread_slot.write(None);
    }
    current
}

/// Drains any objects currently queued on `current`'s active [`DeferredDeleteScope`], leaving the
/// scope installed on the thread, and returns `(current, active_scope)`.
///
/// Reuses the caller's `current` thread pointer on the empty fast path and reloads `current` (and
/// its installed scope) only inside the cold drain branch so neither needs to be spilled across
/// `drain_installed` on hot paths such as `restricted_enter`.
///
/// # Safety
///
/// The caller must ensure:
///
/// * `current` is the calling CPU's initialized, valid, live [`Thread`](thread::Thread) in
///   blockable thread context (`!blocking_disallowed()`), and any installed [`DeferredDeleteScope`]
///   has no aliasing Rust references.
/// * If any objects are queued on the active scope, interrupts are enabled (once the scheduler is
///   active on the calling CPU) and no spinlocks, `ChainLockTransaction`, or locks conflicting with
///   queued object destructors are held.
#[inline]
pub(crate) unsafe fn drain_current_on(
    mut current: *mut thread::Thread,
) -> (*mut thread::Thread, Option<NonNull<DeferredDeleteScope>>) {
    debug_assert!(!crate::arch_rs::blocking_disallowed());
    debug_assert!(current == thread::current_get());
    debug_assert!(!current.is_null());
    // SAFETY: Caller guarantees `current` is the calling CPU's valid, live `Thread`.
    let thread_slot = unsafe { deferred_delete_slot_on(current) };
    // SAFETY: `thread_slot` belongs to the calling thread.
    let Some(scope) = (unsafe { thread_slot.read() }) else {
        return (current, None);
    };
    // SAFETY: `scope` points to the calling thread's installed `DeferredDeleteScope`.
    let head_slot = unsafe { DeferredDeleteScope::head_slot(scope) };
    // SAFETY: `head_slot` is initialized and owned by the calling thread.
    if let Some(first_entry) = unsafe { head_slot.read() } {
        core::hint::cold_path();
        // SAFETY: Caller guarantees `current` is the calling CPU's initialized `Thread` in
        // blockable thread context, `scope` is the calling thread's installed scope with
        // `first_entry` at its head and no aliasing Rust references (`&` or `&mut`), and
        // interrupts/locks satisfy the drain preconditions when queued objects are present.
        unsafe { drain_installed(scope, first_entry) };
        // Reload `current` and its installed scope inside the cold branch so neither stays live in
        // a callee-saved register across `drain_installed` on the hot empty path.
        current = thread::current_get();
        // SAFETY: `current` is still the calling CPU's valid, live `Thread`, and `drain_installed`
        // leaves the active scope installed in `thread_slot`.
        let scope = unsafe { deferred_delete_slot_on(current).read() };
        return (current, scope);
    }
    (current, Some(scope))
}

/// Drains any objects currently queued on the calling thread's active [`DeferredDeleteScope`],
/// leaving the scope installed on the thread.
///
/// Used before blocking waits without a time limit (exception handler responses, thread suspension,
/// pager-backed page requests in `PageRequest::wait`, PMM page reclamation in
/// `AnonymousPageRequest::allocate`, `FutexContext::futex_wait` after `soft_fault`, blocking
/// syscalls that copy in from user memory before waiting (`sys_object_wait_many`,
/// `channel_call_noretry` / `channel_call_finish`, `sys_debug_write` / `sys_debug_send_command`),
/// and hypervisor `Vcpu::enter` guest-entry loops) so that queued destructors and their side
/// effects (`PEER_CLOSED`, `on_zero_handles`, `ZX_VMO_ZERO_CHILDREN`, page reclamation) are not
/// held back for the length of the wait.
///
/// # Safety
///
/// The caller must ensure:
///
/// * The calling CPU's current `Thread` pointer is initialized in blockable thread context
///   (`!blocking_disallowed()`), and any installed [`DeferredDeleteScope`] has no aliasing Rust
///   references.
/// * If any objects are queued on the active scope, interrupts are enabled (once the scheduler is
///   active on the calling CPU) and no spinlocks, `ChainLockTransaction`, or locks conflicting with
///   queued object destructors are held.
#[inline]
pub(crate) unsafe fn drain_current() {
    // SAFETY: Caller guarantees the calling CPU's current `Thread` pointer is initialized in
    // blockable thread context with no aliasing references and drain-safe interrupts/locks when
    // objects are queued.
    let _ = unsafe { drain_current_on(thread::current_get()) };
}

/// Detaches `scope` from `current` after verifying it is empty.
///
/// Companion to [`drain_current_on`] for non-unwinding user-mode transitions (such as
/// `restricted_enter` after disabling interrupts and checking pending signals) that already hold
/// `current` and its active `scope`, avoiding a second per-CPU thread load and slot read.
///
/// # Safety
///
/// The caller must ensure:
///
/// * `current` is the calling CPU's initialized, valid, live [`Thread`](thread::Thread) in
///   blockable thread context (`!blocking_disallowed()`).
/// * `scope` is currently installed as the active [`DeferredDeleteScope`] on `current`, is already
///   empty, is free of aliasing Rust references, and no inner operation currently executing on
///   `current` relies on `scope` remaining active; if the enclosing frame subsequently executes
///   [`leave_raw`] / [`Drop`] instead of abandoning the stack, `scope` must remain live,
///   unmodified, and unaliased until that call completes.
/// * After this returns no scope is installed on the calling thread, so until the stack is
///   abandoned (or another scope is installed) any last-reference release of a deferred-delete
///   object destroys it through the synchronous `enqueue_without_scope` fallback. The caller must
///   therefore either release no such reference in that window, or at each such release have
///   interrupts enabled (once the scheduler is active on the calling CPU) and hold no spinlocks,
///   `ChainLockTransaction`, or locks conflicting with the released object's destructor.
#[inline]
pub(crate) unsafe fn detach_empty_on(
    current: *mut thread::Thread,
    scope: NonNull<DeferredDeleteScope>,
) {
    debug_assert!(!crate::arch_rs::blocking_disallowed());
    debug_assert!(current == thread::current_get());
    debug_assert!(!current.is_null());
    // SAFETY: Caller guarantees `current` is the calling CPU's valid, live `Thread`.
    let thread_slot = unsafe { deferred_delete_slot_on(current) };
    // SAFETY: Caller guarantees `scope` is installed in `current`'s `thread_slot`, is empty, and
    // is free of aliasing Rust references.
    unsafe { detach_installed_empty(scope, thread_slot) };
}

/// Drains any objects queued on the calling thread and detaches any installed
/// [`DeferredDeleteScope`].
///
/// # Safety
///
/// The caller must ensure:
///
/// * The calling CPU's current `Thread` pointer is initialized in blockable thread context
///   (`!blocking_disallowed()`), any installed [`DeferredDeleteScope`] is free of aliasing Rust
///   references (remaining live, unmodified, and unaliased until any subsequent [`leave_raw`] /
///   [`Drop`] call on that frame completes), and no inner operation currently executing on this
///   thread relies on the installed scope remaining active (even if empty).
/// * If any objects are queued on the active scope, interrupts are enabled (once the scheduler is
///   active on the calling CPU) and no spinlocks, `ChainLockTransaction`, or locks conflicting with
///   queued object destructors are held (interrupts may remain disabled on empty kernel-thread exit
///   paths where no objects are queued).
/// * After this returns no scope is installed on the calling thread, so until the stack is
///   abandoned (or another scope is installed) any last-reference release of a deferred-delete
///   object destroys it through the synchronous `enqueue_without_scope` fallback. The caller must
///   therefore either release no such reference in that window, or at each such release have
///   interrupts enabled (once the scheduler is active on the calling CPU) and hold no spinlocks,
///   `ChainLockTransaction`, or locks conflicting with the released object's destructor.
#[inline]
pub(crate) unsafe fn drain_and_detach_current() {
    debug_assert!(!crate::arch_rs::blocking_disallowed());
    // SAFETY: Caller guarantees an initialized `Thread` in blockable thread context.
    let thread_slot = unsafe { current_deferred_delete_slot() };
    // SAFETY: `thread_slot` belongs to the calling thread.
    let Some(scope) = (unsafe { thread_slot.read() }) else {
        return;
    };
    // SAFETY: `scope` points to the calling thread's installed `DeferredDeleteScope`.
    let head_slot = unsafe { DeferredDeleteScope::head_slot(scope) };
    // SAFETY: `head_slot` is initialized and owned by the calling thread.
    if let Some(first_entry) = unsafe { head_slot.read() } {
        core::hint::cold_path();
        // SAFETY: Caller guarantees the calling CPU's current `Thread` pointer is initialized in
        // blockable thread context, `scope` is installed on the calling thread with `first_entry`
        // at its head and no aliasing Rust references (`&` or `&mut`), and interrupts/locks
        // satisfy the drain preconditions when queued objects are present.
        unsafe { drain_installed(scope, first_entry) };
    }
    // SAFETY: `scope` remains installed in `thread_slot` without aliasing references and `head` is
    // now `None` (either initially or after `drain_installed` drained it above).
    unsafe { detach_installed_empty(scope, thread_slot) };
}

/// Tags `ptr` with `kind` in its low 2 bits while preserving pointer provenance.
///
/// # Safety
///
/// The caller must ensure:
///
/// * `ptr` is at least 8-byte aligned (`(ptr.addr().get() & ALIGN_MASK) == 0`).
/// * `ptr` points to a live, uniquely owned (`refcount == 0`) object of the concrete type
///   identified by `kind`, so that the returned entry upholds the [`TaggedEntry`] safety invariant:
///   - For `Dispatcher`, `ptr` is the offset-0 `Dispatcher` address of a concrete C++ dispatcher
///     allocation (whose provenance was exposed by `rust_dispatcher_init`); [`destroy_entry`]
///     later deletes it via [`Dispatcher::destroy_deferred`].
///   - For `VmObject`, `ptr` is the offset-0 `VmObject` base-subobject pointer of a live,
///     initialized heap-allocated `VmObjectPaged` or `VmObjectPhysical` (allocated via
///     `allocate_exposed`), and any concurrent accesses prior to subtype destructor unlinking use
///     only shared references and synchronized interior-mutable fields without mutating immutable
///     fields or calling `AddRef`; [`destroy_entry`] later destroys it via
///     [`VmObject::destroy_deferred`].
///   - For `TestObject`, `ptr` is an allocation with an initialized `TestDeferredHeader` at offset
///     0 upholding its `destroy` safety invariant.
#[inline]
unsafe fn tag_ptr(ptr: NonNull<u8>, kind: DeferredDeleteKind) -> TaggedEntry {
    debug_assert!(
        (ptr.addr().get() & ALIGN_MASK) == 0,
        "deferred delete object must be 8-byte aligned",
    );
    debug_assert!((kind as usize) <= TAG_MASK, "DeferredDeleteKind exceeds TAG_MASK");
    ptr.map_addr(|addr| addr | (kind as usize))
}

/// Extracts `(untagged_ptr, raw_tag)` from `entry` while preserving pointer provenance.
///
/// # Safety
///
/// The caller must ensure `entry` was constructed from an 8-byte-aligned non-null pointer ORed with
/// tag bits within [`TAG_MASK`], so clearing [`TAG_MASK`] leaves a non-zero address.
#[inline]
unsafe fn untag_ptr(entry: TaggedEntry) -> (NonNull<u8>, usize) {
    let tag = entry.addr().get() & TAG_MASK;
    // SAFETY: Caller guarantees `entry` is an 8-byte-aligned non-null pointer ORed with low tag
    // bits inside `TAG_MASK`, so clearing `TAG_MASK` produces a non-zero address.
    let ptr = unsafe { entry.map_addr(|addr| NonZeroUsize::new_unchecked(addr.get() & !TAG_MASK)) };
    (ptr, tag)
}

/// Appends `(entry, node)` to the tail of `scope` in $O(1)$ time, transferring ownership of the
/// object and `node` to `scope`.
///
/// # Safety
///
/// The caller must ensure:
///
/// * `scope` is a valid, installed [`DeferredDeleteScope`] on the calling thread (`tail` is
///   `Some(...)`) without aliasing Rust references.
/// * `entry` upholds the [`TaggedEntry`] safety invariant (`refcount == 0`) with embedded `node`,
///   and `node` is currently `UNQUEUED`.
/// * Ownership of the object referenced by `entry` and its embedded `node` transfers to `scope`:
///   the caller must never access, move, drop, deallocate, or form references (`&` or `&mut`) to
///   the object or `node` after calling `append_to_scope`.
#[inline]
unsafe fn append_to_scope(
    scope: NonNull<DeferredDeleteScope>,
    entry: TaggedEntry,
    node: NonNull<DeferredDeleteNode>,
) {
    // SAFETY: Caller guarantees `node` is valid, exclusively owned, and unqueued.
    let new_tail = unsafe { DeferredDeleteNode::mark_queued_tail(node) };
    // SAFETY: Caller guarantees `scope` is valid and installed on the calling thread, so
    // `tail_slot` holds `Some(prev_next_slot)` pointing either to `scope.head` or to the previous
    // tail node's `next` field.
    unsafe {
        let tail_slot = DeferredDeleteScope::tail_slot(scope);
        let tail = tail_slot.read();
        debug_assert!(tail.is_some());
        let prev_next_slot = tail.unwrap_unchecked();
        prev_next_slot.write(Some(entry));
        tail_slot.write(Some(new_tail));
    }
}

/// Enqueues `(entry, node)` onto the current thread's [`DeferredDeleteScope`], or drains it
/// synchronously via an iterative stack-local scope if no entry-point scope is active.
///
/// # Safety
///
/// The caller must ensure:
///
/// * `entry` upholds the [`TaggedEntry`] safety invariant (`refcount == 0`) with embedded
///   [`DeferredDeleteNode`] `node` (`UNQUEUED`), and ownership of the object and `node` transfers
///   to the deferred deletion queue: the caller must never access, move, drop, deallocate, or form
///   references (`&` or `&mut`) to the object or `node` after calling `enqueue_entry`.
/// * The calling CPU's current `Thread` pointer is initialized (after `construct_first_thread` /
///   `create_idle_thread`) in blockable thread context (`!blocking_disallowed()`), and any
///   installed [`DeferredDeleteScope`] has no aliasing Rust references.
/// * If no [`DeferredDeleteScope`] is installed on the calling thread, interrupts are enabled (once
///   the scheduler is active on the calling CPU) and no spinlocks, `ChainLockTransaction`, or locks
///   conflicting with `entry`'s destructor are held.
///
/// # Panics
///
/// Panics in all build configurations if `blocking_disallowed()`. Entry points keep a scope
/// installed for their whole duration, so a last-reference release from interrupt context would
/// otherwise append to the *interrupted* thread's scope through the non-atomic tail update in
/// `append_to_scope`, corrupting that thread's queue and running the destructor on the wrong
/// thread. The check is a single per-CPU load.
#[inline]
unsafe fn enqueue_entry(entry: TaggedEntry, node: NonNull<DeferredDeleteNode>) {
    assert!(
        !crate::arch_rs::blocking_disallowed(),
        "cannot enqueue deferred object destruction when blocking is disallowed",
    );
    // SAFETY: Caller guarantees an initialized `Thread` in blockable thread context.
    let thread_slot = unsafe { current_deferred_delete_slot() };
    // SAFETY: `thread_slot` belongs to the calling thread.
    if let Some(scope) = unsafe { thread_slot.read() } {
        // SAFETY: `scope` is installed on the calling thread without aliasing references, and
        // caller transfers unique ownership of valid `entry` and unqueued `node`.
        unsafe { append_to_scope(scope, entry, node) };
        return;
    }

    core::hint::cold_path();
    // SAFETY: `thread_slot.read()` was `None` (no outer `DeferredDeleteScope` is installed on the
    // calling thread), and caller upholds all `entry`, `node`, thread-context, interrupt, and lock
    // preconditions.
    unsafe { enqueue_without_scope(entry, node) };
}

/// Fallback when no entry-point [`DeferredDeleteScope`] is installed on the calling thread.
///
/// Installs a temporary [`DeferredDeleteScope`] in stack `MaybeUninit` storage so that destroying
/// `entry` and any objects transitively dropped by its destructor still executes iteratively in
/// $O(1)$ stack space while completing synchronously before returning to the caller.
///
/// # Safety
///
/// The caller must ensure:
///
/// * No [`DeferredDeleteScope`] is currently installed on the calling thread
///   (`current_deferred_delete_slot()` holds `None`).
/// * `entry` upholds the [`TaggedEntry`] safety invariant (`refcount == 0`) with embedded
///   [`DeferredDeleteNode`] `node` (`UNQUEUED`), and ownership of the object and `node` transfers
///   to this function: the caller must never access, move, drop, deallocate, or form references
///   (`&` or `&mut`) to the object or `node` after calling `enqueue_without_scope`.
/// * The calling CPU's current `Thread` pointer is initialized (after `construct_first_thread` /
///   `create_idle_thread`) in blockable thread context (`!blocking_disallowed()`), interrupts are
///   enabled (once the scheduler is active on the calling CPU), and no spinlocks,
///   `ChainLockTransaction`, or locks conflicting with `entry`'s destructor are held.
#[cold]
#[inline(never)]
unsafe fn enqueue_without_scope(entry: TaggedEntry, node: NonNull<DeferredDeleteNode>) {
    debug_assert!(
        // SAFETY: Caller guarantees an initialized `Thread`.
        unsafe { current_deferred_delete_slot().read() }.is_none(),
        "enqueue_without_scope called while a DeferredDeleteScope is already installed",
    );
    let mut scope = MaybeUninit::<DeferredDeleteScope>::uninit();
    let scope_ptr = NonNull::from_mut(&mut scope).cast::<DeferredDeleteScope>();
    // SAFETY: `scope_ptr` is aligned, writable for `size_of::<DeferredDeleteScope>()` bytes, not
    // already active on any thread, and stays live on this stack frame without any `&` or `&mut`
    // reference to `scope` after `scope_ptr` is formed until the matching `leave_raw` call below
    // completes; caller guarantees an initialized `Thread` in blockable thread context.
    unsafe { enter_raw(scope_ptr) };
    // SAFETY: Caller guarantees no outer scope was installed on the calling thread, so the call
    // above installed `scope_ptr` as the active scope (`tail` is `Some`), and nothing but
    // `scope_ptr` refers to it. `entry` upholds the `TaggedEntry` invariant with its unqueued
    // `node`, and the caller transferred ownership of both, which are not touched again here.
    unsafe { append_to_scope(scope_ptr, entry, node) };
    // SAFETY: Upholds the `leave_raw` preconditions: `scope_ptr` was initialized above on this
    // thread and is still live, unmodified outside deferred-deleter operations, and unaliased;
    // it is neither nested nor detached; and the caller guarantees blockable thread context with
    // interrupts enabled (once the scheduler is active on the calling CPU) and no spinlocks,
    // `ChainLockTransaction`, or locks conflicting with `entry`'s destructor held. Everything
    // else drained here is queued by that destructor.
    unsafe { leave_raw(scope_ptr) };
}

/// Local RAII guard equivalent to [`thread::AutoExpiringPreemptDisabler`] that projects
/// [`PreemptionState`](thread::PreemptionState) from an already-loaded `current` thread pointer
/// instead of calling [`thread::current_get`].
///
/// Reusing `current` avoids an extra per-CPU current-thread load and callee-saved register in
/// out-of-line drain frames such as `do_syscall_post_drain`.
#[must_use = "if unused, the timeslice extension is cleared immediately"]
struct DrainTimesliceExtension {
    // Safety invariant: `current` is the calling CPU's initialized, valid, live `Thread` in
    // blockable thread context (`!blocking_disallowed()`), and remains valid on the same thread
    // for the guard's lifetime because this type is `!Send + !Sync`.
    current: *mut thread::Thread,
    should_clear: bool,
}

static_assert_not_impl!(DrainTimesliceExtension: Send);
static_assert_not_impl!(DrainTimesliceExtension: Sync);

impl DrainTimesliceExtension {
    /// Sets a timeslice extension for `max_deferral_duration` on `current` if one is not already
    /// present, returning a guard that clears it on drop iff this call installed it.
    ///
    /// # Safety
    ///
    /// The caller must ensure `current` is the calling CPU's initialized, valid, live
    /// [`Thread`](thread::Thread) in blockable thread context (`!blocking_disallowed()`), and that
    /// blocking remains allowed on the same thread when the returned guard is dropped.
    #[inline(always)]
    unsafe fn new(
        current: *mut thread::Thread,
        max_deferral_duration: crate::platform_rs::timer::DurationMono,
    ) -> Self {
        debug_assert!(!current.is_null());
        // SAFETY: Caller guarantees `current` is the calling CPU's valid, live `Thread`.
        // `Thread::preemption_state_ptr` projects its `PreemptionState` field without forming
        // `&Thread`, and the temporary `&PreemptionState` ends when `set_timeslice_extension`
        // returns.
        let should_clear = unsafe {
            (*thread::Thread::preemption_state_ptr(current))
                .set_timeslice_extension(max_deferral_duration.0)
        };
        Self { current, should_clear }
    }
}

impl Drop for DrainTimesliceExtension {
    #[inline(always)]
    fn drop(&mut self) {
        if self.should_clear {
            // SAFETY: By the `DrainTimesliceExtension` safety invariant and `!Send + !Sync`,
            // `self.current` is still the calling CPU's valid, live `Thread` in blockable thread
            // context. `Thread::preemption_state_ptr` projects its `PreemptionState` field without
            // forming `&Thread`.
            unsafe {
                (*thread::Thread::preemption_state_ptr(self.current)).clear_timeslice_extension();
            }
        }
    }
}

/// Core iterative drain loop shared by [`drain_and_leave_syscall_root`],
/// [`drain_and_detach_installed`], and [`drain_installed`].
///
/// Starts directly from the already-loaded `first_entry` so callers do not pay for a second `head`
/// load and null check before destroying the first object, and reuses the caller's `current`
/// thread pointer for timeslice-extension setup and teardown. `scope` remains registered on the
/// calling thread throughout the loop so any objects dropped inside destructors are appended to
/// the tail of `scope` and destroyed in subsequent iterations.
///
/// # Safety
///
/// The caller must ensure:
///
/// * `current` is the calling CPU's initialized, valid, live [`Thread`](thread::Thread) (after
///   `construct_first_thread` / `create_idle_thread`) in blockable thread context
///   (`!blocking_disallowed()`).
/// * `scope` is installed on the calling thread without aliasing Rust references (`&` or `&mut`),
///   and `scope.head` currently holds `Some(first_entry)` where `first_entry` upholds the
///   [`TaggedEntry`] safety invariant.
/// * Interrupts are enabled (once the scheduler is active on the calling CPU), and no spinlocks,
///   `ChainLockTransaction`, or locks conflicting with queued object destructors are held.
#[inline(always)]
unsafe fn drain_scope_from_first(
    current: *mut thread::Thread,
    scope: NonNull<DeferredDeleteScope>,
    first_entry: TaggedEntry,
) {
    // SAFETY: Forwarded from caller.
    unsafe {
        drain_scope_from_first_with_extension(
            current,
            scope,
            first_entry,
            thread::AutoExpiringPreemptDisabler::DEFAULT_TIMESLICE_EXTENSION,
        );
    }
}

/// Core iterative drain loop parameterized by the timeslice-extension duration held across the
/// drain pass.
///
/// Production callers invoke [`drain_scope_from_first`] with
/// [`thread::AutoExpiringPreemptDisabler::DEFAULT_TIMESLICE_EXTENSION`]; kernel unit tests pass
/// `DurationMono::INFINITE` to verify extension presence deterministically without racing a
/// 150 us expiry under emulation or sanitizers.
///
/// # Safety
///
/// Same preconditions as [`drain_scope_from_first`].
#[inline(always)]
unsafe fn drain_scope_from_first_with_extension(
    current: *mut thread::Thread,
    scope: NonNull<DeferredDeleteScope>,
    first_entry: TaggedEntry,
    extension_duration: crate::platform_rs::timer::DurationMono,
) {
    debug_assert!(current == thread::current_get());
    debug_assert!(!current.is_null());
    debug_assert!(
        !crate::arch_rs::blocking_disallowed(),
        "cannot drain deferred object deletions when blocking is disallowed",
    );
    debug_assert!(
        crate::arch_rs::ops::num_spinlocks_held() == 0,
        "cannot drain deferred object deletions while holding a spinlock",
    );
    crate::kconcurrent::debug_assert_no_transaction_active();
    debug_assert!(
        !crate::arch_rs::ints_disabled()
            || !crate::kernel::scheduler::peek_is_active(crate::arch_rs::curr_cpu_num()),
        "cannot drain deferred object deletions with interrupts disabled once scheduler is active",
    );

    // Amortize timeslice-extension setup and teardown (`PreemptionState` relaxed loads/stores and
    // pending-preemption checks) across `CriticalMutex` acquisitions (such as `TheHeapLock` in
    // `sized_free`) performed while draining this scope, reusing `current` to avoid an extra
    // per-CPU thread load. This saves instructions once a drain performs at least two
    // `CriticalMutex` acquisitions, trading off extra setup/teardown work on single-acquisition
    // drains and wider local preemption deferral across destructors (see
    // `zircon/kernel/docs/deferred_destruction.md`).
    // SAFETY: Caller guarantees `current` is the calling CPU's initialized, valid, live `Thread`
    // in blockable thread context (`!blocking_disallowed()`), and this guard is dropped at the end
    // of this function on the same thread in blockable thread context.
    let _preempt_disable = unsafe { DrainTimesliceExtension::new(current, extension_duration) };

    // SAFETY: `scope` is valid and exclusively accessed by the calling thread.
    let head_slot = unsafe { DeferredDeleteScope::head_slot(scope) };
    // SAFETY: `scope` is valid and exclusively accessed by the calling thread.
    let tail_slot = unsafe { DeferredDeleteScope::tail_slot(scope) };
    debug_assert!(
        // SAFETY: `head_slot` is initialized and owned by the calling thread; `Option<TaggedEntry>`
        // uses the null-pointer optimization and matches `*mut u8`.
        unsafe { head_slot.cast::<*mut u8>().read() } == first_entry.as_ptr(),
        "drain_scope_from_first called with stale head entry",
    );

    let mut destroyed_count: usize = 0;
    let mut entry = first_entry;
    loop {
        destroyed_count += 1;
        debug_assert!(
            destroyed_count <= MAX_DEFERRED_DELETIONS,
            "deferred deletion exceeded {} iterations; possible reference cycle",
            MAX_DEFERRED_DELETIONS,
        );

        // Unlink `entry` from `scope` *before* running its destructor so `scope` is completely
        // consistent if the destructor enqueues additional objects.
        // SAFETY: `entry` was placed on `scope` by `append_to_scope` and upholds the `TaggedEntry`
        // safety invariant.
        let node = unsafe { entry_delete_node(entry) };
        // SAFETY: `node` is the head node currently in `scope`.
        let next = unsafe { DeferredDeleteNode::take_next(node) };
        // SAFETY: `head_slot` and `tail_slot` are owned by the calling thread.
        unsafe {
            head_slot.write(next);
            if next.is_none() {
                tail_slot.write(Some(head_slot));
            }
        }

        // SAFETY: `entry` upholds the `TaggedEntry` safety invariant, its `node` was unlinked
        // above, the caller guarantees an initialized current `Thread` pointer in blockable thread
        // context with interrupts enabled (once the scheduler is active on the calling CPU), no
        // aliasing Rust references (`&` or `&mut`) to the installed `DeferredDeleteScope`, and no
        // spinlocks, `ChainLockTransaction`, or conflicting locks held, and `entry` is not used
        // again.
        unsafe { destroy_entry(entry) };

        // SAFETY: `head_slot` is initialized and owned by the calling thread throughout the loop.
        let Some(next_entry) = (unsafe { head_slot.read() }) else {
            break;
        };
        entry = next_entry;
    }
}

/// Drains all queued items on `scope` starting from `first_entry` and unlinks `scope` from the
/// current thread.
///
/// # Safety
///
/// The caller must ensure the calling CPU's current `Thread` pointer is initialized (after
/// `construct_first_thread` / `create_idle_thread`), `scope` is currently installed as the
/// outermost [`DeferredDeleteScope`] on the calling thread with `first_entry` at `head` and
/// without aliasing Rust references (`&` or `&mut`), in blockable thread context
/// (`!blocking_disallowed()`), with interrupts enabled (once the scheduler is active on the
/// calling CPU), and with no spinlocks, `ChainLockTransaction`, or locks conflicting with queued
/// object destructors held.
#[inline(never)]
unsafe fn drain_and_detach_installed(
    scope: NonNull<DeferredDeleteScope>,
    first_entry: TaggedEntry,
) {
    let current = thread::current_get();
    // SAFETY: This function's preconditions are those of `drain_scope_from_first` (`current` is
    // the calling CPU's initialized, valid, live `Thread`, `scope` is installed with `first_entry`
    // at `head` -- which upholds the `TaggedEntry` invariant -- and no aliasing `&`/`&mut`
    // references, blockable thread context, interrupts enabled, and no conflicting locks).
    unsafe { drain_scope_from_first(current, scope, first_entry) };
    // SAFETY: `current` is the calling CPU's initialized, valid, live `Thread`.
    let thread_slot = unsafe { deferred_delete_slot_on(current) };
    // SAFETY: Draining leaves `scope` installed in `thread_slot` and returns once `head` is
    // `None`, and the caller guarantees no Rust reference aliases `scope`.
    unsafe { detach_installed_empty(scope, thread_slot) };
}

/// Iteratively pops and destroys every entry on `scope` starting from `first_entry` until empty.
///
/// `scope` remains registered on the calling thread throughout the loop so any objects dropped
/// inside destructors are appended to the tail of `scope` and destroyed in subsequent iterations.
///
/// # Safety
///
/// The caller must ensure:
///
/// * The calling CPU's current `Thread` pointer is initialized (after `construct_first_thread` /
///   `create_idle_thread`) in blockable thread context (`!blocking_disallowed()`).
/// * `scope` is installed on the calling thread without aliasing Rust references (`&` or `&mut`),
///   and `scope.head` currently holds `Some(first_entry)`.
/// * Interrupts are enabled (once the scheduler is active on the calling CPU), and no spinlocks,
///   `ChainLockTransaction`, or locks conflicting with queued object destructors are held.
#[inline(never)]
unsafe fn drain_installed(scope: NonNull<DeferredDeleteScope>, first_entry: TaggedEntry) {
    let current = thread::current_get();
    // SAFETY: This function's preconditions are those of `drain_scope_from_first` (`current` is
    // the calling CPU's initialized, valid, live `Thread`, and every entry queued on `scope.head`
    // upholds the `TaggedEntry` invariant).
    unsafe { drain_scope_from_first(current, scope, first_entry) };
}

/// Test-only helper that drains the calling thread's active [`DeferredDeleteScope`] using an
/// explicit `extension_duration` (such as `DurationMono::INFINITE`), leaving the scope installed.
///
/// # Safety
///
/// Same preconditions as [`drain_current`].
#[cfg(ktest)]
unsafe fn drain_current_with_extension(
    extension_duration: crate::platform_rs::timer::DurationMono,
) {
    let current = thread::current_get();
    // SAFETY: Caller guarantees an initialized `Thread` in blockable thread context.
    let thread_slot = unsafe { deferred_delete_slot_on(current) };
    // SAFETY: `thread_slot` belongs to the calling thread.
    let Some(scope) = (unsafe { thread_slot.read() }) else {
        return;
    };
    // SAFETY: `scope` points to the calling thread's installed `DeferredDeleteScope`.
    let head_slot = unsafe { DeferredDeleteScope::head_slot(scope) };
    // SAFETY: `head_slot` is initialized and owned by the calling thread.
    if let Some(first_entry) = unsafe { head_slot.read() } {
        // SAFETY: Caller guarantees `current` is the calling CPU's initialized `Thread` in
        // blockable thread context, `scope` is installed on the calling thread with `first_entry`
        // at its head and no aliasing Rust references (`&` or `&mut`), and interrupts/locks satisfy
        // the drain preconditions when queued objects are present.
        unsafe {
            drain_scope_from_first_with_extension(current, scope, first_entry, extension_duration);
        }
    }
}

/// Returns the embedded [`DeferredDeleteNode`] pointer for a tagged queue `entry`.
///
/// # Safety
///
/// The caller must ensure `entry` upholds the [`TaggedEntry`] safety invariant: it is an
/// 8-byte-aligned non-null pointer to a live, uniquely owned participating object ORed with the
/// valid active `DeferredDeleteKind` discriminant (within [`TAG_MASK`]) for that pointee type.
#[inline]
unsafe fn entry_delete_node(entry: TaggedEntry) -> NonNull<DeferredDeleteNode> {
    // SAFETY: Caller guarantees `entry` is an 8-byte-aligned non-null pointer ORed with low tag
    // bits inside `TAG_MASK`.
    let (ptr, tag) = unsafe { untag_ptr(entry) };
    match tag {
        x if x == DeferredDeleteKind::Dispatcher as usize => {
            // SAFETY: By the `TaggedEntry` invariant upheld by the caller, a `Dispatcher` tag
            // makes `ptr` the offset-0 `Dispatcher` address of a live concrete dispatcher object
            // whose reference count is zero.
            unsafe { Dispatcher::delete_node_raw(ptr.cast::<Dispatcher>()) }
        }
        x if x == DeferredDeleteKind::VmObject as usize => {
            // SAFETY: By the `TaggedEntry` invariant upheld by the caller, a `VmObject` tag makes
            // `ptr` the offset-0 `VmObject` base-subobject pointer of a live object whose
            // reference count is zero.
            unsafe { VmObject::delete_node_raw(ptr.cast::<VmObject>()) }
        }
        #[cfg(ktest)]
        x if x == DeferredDeleteKind::TestObject as usize => {
            // SAFETY: Caller guarantees `entry` upholds `TaggedEntry`, so `TestObject` identifies
            // `ptr` as a valid, aligned `NonNull<TestDeferredHeader>` whose `delete_node` field is
            // in-bounds and non-null.
            unsafe {
                NonNull::new_unchecked(
                    &raw mut (*ptr.cast::<TestDeferredHeader>().as_ptr()).delete_node,
                )
            }
        }
        _ => {
            debug_assert!(false, "invalid DeferredDeleteKind tag: {tag}");
            // SAFETY: Caller guarantees `entry` carries a valid active `DeferredDeleteKind`
            // discriminant, and every active variant is matched above.
            unsafe { core::hint::unreachable_unchecked() }
        }
    }
}

/// Destroys and frees the object referenced by a tagged queue `entry`.
///
/// # Safety
///
/// The caller must ensure:
///
/// * `entry` upholds the [`TaggedEntry`] safety invariant: it is an 8-byte-aligned non-null pointer
///   to a live, uniquely owned (`refcount == 0`) participating object ORed with the valid active
///   `DeferredDeleteKind` discriminant (within [`TAG_MASK`]) for that pointee type.
/// * The object's embedded [`DeferredDeleteNode`] has already been unlinked via
///   [`DeferredDeleteNode::take_next`].
/// * The calling CPU's current `Thread` pointer is initialized (after `construct_first_thread` /
///   `create_idle_thread`) in blockable thread context (`!blocking_disallowed()`), with interrupts
///   enabled (once the scheduler is active on the calling CPU), and with no spinlocks,
///   `ChainLockTransaction`, or locks conflicting with the object's destructor held.
/// * Any [`DeferredDeleteScope`] installed on the calling thread has no aliasing Rust references
///   (`&` or `&mut`), since the destructor may transitively drop other deferred-delete objects and
///   invoke [`enqueue_entry`].
/// * Ownership of the object is consumed: `entry` must not be used after this call.
#[inline]
unsafe fn destroy_entry(entry: TaggedEntry) {
    // SAFETY: Caller guarantees `entry` is an 8-byte-aligned non-null pointer ORed with low tag
    // bits inside `TAG_MASK`.
    let (ptr, tag) = unsafe { untag_ptr(entry) };
    match tag {
        x if x == DeferredDeleteKind::Dispatcher as usize => {
            // SAFETY: By the `TaggedEntry` invariant upheld by the caller, a `Dispatcher` tag
            // makes `ptr` the offset-0 `Dispatcher` address of a live, uniquely owned
            // (`refcount == 0`) concrete C++ dispatcher allocation (whose provenance was exposed by
            // `rust_dispatcher_init`). This function's preconditions supply the rest of
            // `destroy_deferred`'s contract verbatim: the node is already unlinked, the calling
            // CPU's current `Thread` pointer is initialized in blockable thread context with
            // interrupts enabled (once the scheduler is active on the calling CPU) and no
            // spinlocks, `ChainLockTransaction`, or conflicting locks held, any installed
            // `DeferredDeleteScope` has no aliasing Rust references (`&` or `&mut`), and ownership
            // is consumed here.
            unsafe { Dispatcher::destroy_deferred(ptr.cast::<Dispatcher>()) };
        }
        x if x == DeferredDeleteKind::VmObject as usize => {
            // SAFETY: By the `TaggedEntry` invariant upheld by the caller, a `VmObject` tag makes
            // `ptr` the offset-0 `VmObject` base-subobject pointer of a live, initialized,
            // uniquely owned (`refcount == 0`) heap-allocated `VmObjectPaged` or `VmObjectPhysical`
            // (allocated via `allocate_exposed`), with no concurrent accesses mutating immutable
            // fields (`options`, `canary`, `VmObjectPaged` immutable fields/padding, or
            // `VmObjectPhysical` immutable `size`, `base`, `is_slice`, `parent_user_id`, and
            // padding) or calling `AddRef`. This function's preconditions supply the rest of
            // `VmObject::destroy_deferred`'s contract verbatim: the embedded `DeferredDeleteNode`
            // is already unlinked, the calling CPU's current `Thread` pointer is initialized in
            // blockable thread context (`!blocking_disallowed()`) with interrupts enabled (once the
            // scheduler is active on the calling CPU), no spinlocks, `ChainLockTransaction`, or
            // conflicting locks held, and no aliasing Rust references to any installed
            // `DeferredDeleteScope`, and ownership is consumed here.
            unsafe { VmObject::destroy_deferred(ptr.cast::<VmObject>()) };
        }
        #[cfg(ktest)]
        x if x == DeferredDeleteKind::TestObject as usize => {
            // SAFETY: Caller guarantees `entry` upholds `TaggedEntry`, so `TestObject` identifies
            // `ptr` as a uniquely owned, aligned `NonNull<TestDeferredHeader>` at offset 0 of its
            // allocation whose `delete_node` has been unlinked.
            let destroy = unsafe { (*ptr.cast::<TestDeferredHeader>().as_ptr()).destroy };
            // SAFETY: `TestDeferredHeader::destroy`'s safety invariant guarantees `destroy(ptr)` is
            // sound when called once on the uniquely owned untagged `TestDeferredHeader` pointer
            // after unlinking `delete_node`, and the caller guarantees an initialized current
            // `Thread` pointer in blockable thread context with interrupts enabled, no conflicting
            // locks held, and no aliasing Rust references (`&` or `&mut`) to any installed
            // `DeferredDeleteScope` in case `destroy` transitively drops another test object.
            unsafe { destroy(ptr) };
        }
        _ => {
            debug_assert!(false, "invalid DeferredDeleteKind tag: {tag}");
            // SAFETY: Caller guarantees `entry` carries a valid active `DeferredDeleteKind`
            // discriminant, and every active variant is matched above.
            unsafe { core::hint::unreachable_unchecked() }
        }
    }
}

/// Enqueues `vmo` for deferred destruction using its embedded `node`.
///
/// # Safety
///
/// The caller must ensure:
///
/// * `vmo` is the valid, 8-byte-aligned offset-0 `VmObject` base-subobject pointer of a live,
///   initialized heap-allocated `VmObjectPaged` or `VmObjectPhysical` (allocated via
///   `allocate_exposed`) whose final strong reference count has reached zero; `node` points to
///   `vmo`'s embedded, unqueued [`DeferredDeleteNode`]; any concurrent accesses prior to subtype
///   destructor unlinking use only shared references and synchronized interior-mutable fields
///   without mutating immutable fields (`options`, `canary`, `VmObjectPaged` immutable
///   fields/padding, or `VmObjectPhysical` immutable `size`, `base`, `is_slice`, `parent_user_id`,
///   and padding) or calling `AddRef`; and ownership of `vmo` and `node` transfers to the deferred
///   deletion queue.
/// * The calling CPU's current `Thread` pointer is initialized (after `construct_first_thread` /
///   `create_idle_thread`) in blockable thread context (`!blocking_disallowed()`), and any
///   installed [`DeferredDeleteScope`] has no aliasing Rust references.
/// * If no [`DeferredDeleteScope`] is installed on the calling thread, interrupts are enabled (once
///   the scheduler is active on the calling CPU) and no spinlocks, `ChainLockTransaction`, or locks
///   conflicting with `vmo`'s destructor are held.
#[inline]
pub(crate) unsafe fn enqueue_vm_object(vmo: NonNull<VmObject>, node: NonNull<DeferredDeleteNode>) {
    // SAFETY: Caller guarantees `vmo` is a valid, 8-byte-aligned, uniquely owned (`refcount == 0`)
    // offset-0 `VmObject` base-subobject pointer of a live, initialized heap-allocated
    // `VmObjectPaged` or `VmObjectPhysical` (`allocate_exposed`) with no concurrent accesses
    // mutating immutable fields or calling `AddRef`.
    let entry = unsafe { tag_ptr(vmo.cast::<u8>(), DeferredDeleteKind::VmObject) };
    // SAFETY: Caller transfers unique ownership of `vmo` (`entry`, upholding `TaggedEntry`) and
    // its embedded unqueued `node`, runs on an initialized `Thread` in blockable thread context
    // with no aliasing references to any installed `DeferredDeleteScope`, and satisfies the
    // synchronous-fallback interrupt and lock preconditions if no scope is active.
    unsafe { enqueue_entry(entry, node) };
}

// ============================================================================
// C++ FFI Entry Points
// ============================================================================

/// Initializes a C++ `DeferredDeleteNode`'s `OpaqueStorage` in place in the unqueued state.
#[unsafe(no_mangle)]
pub extern "C" fn rust_deferred_delete_node_init(storage: &mut MaybeUninit<DeferredDeleteNode>) {
    storage.write(DeferredDeleteNode::new());
}

/// Destroys a C++ `DeferredDeleteNode`'s `OpaqueStorage` in place, asserting in debug builds that
/// it is not still queued.
///
/// # Safety
///
/// The caller must ensure:
///
/// * `storage` holds an initialized [`DeferredDeleteNode`] that is currently unqueued (not linked
///   in any [`DeferredDeleteScope`], with no live scope `head`, `next`, or `tail` pointers
///   referencing `storage`, and with `next == UNQUEUED` in debug builds).
/// * `storage` will not be dropped or accessed as initialized again (unless re-initialized via
///   [`rust_deferred_delete_node_init`]).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rust_deferred_delete_node_destroy(
    storage: &mut MaybeUninit<DeferredDeleteNode>,
) {
    // SAFETY: Caller guarantees `storage` contains an initialized, unqueued `DeferredDeleteNode`
    // (with no live `DeferredDeleteScope` pointers referencing `storage`) that will not be dropped
    // or accessed as initialized again.
    unsafe { storage.assume_init_drop() };
}

/// Initializes and enters a C++ `DeferredDeleteScope`'s `OpaqueStorage`.
///
/// # Safety
///
/// The caller must ensure:
///
/// * `scope` is 8-byte aligned, writable for `size_of::<DeferredDeleteScope>()` bytes, not already
///   active on the current thread (or any other thread), and remains live at that fixed stack
///   address, unmodified outside deferred-deleter operations and without any aliasing Rust
///   reference (`&` or `&mut`), until the matching [`rust_deferred_delete_scope_leave`] call
///   completes (or, if [`rust_deferred_delete_scope_leave`] is skipped on a non-returning stack
///   transition after detaching `scope` via `detach_empty_on` or `drain_and_detach_current`,
///   until that detach call completes).
/// * [`rust_deferred_delete_scope_leave`] is called on `scope` (not skipped or leaked) before
///   `scope` is deallocated, reused, or referenced, unless `scope` has already been detached via
///   `detach_empty_on` or `drain_and_detach_current` on a non-returning stack transition that
///   never subsequently calls [`rust_deferred_delete_scope_leave`] on `scope`.
/// * The calling CPU's current `Thread` pointer is initialized (after `construct_first_thread` /
///   `create_idle_thread`) in blockable thread context (`!blocking_disallowed()`).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rust_deferred_delete_scope_enter(scope: NonNull<DeferredDeleteScope>) {
    // SAFETY: Caller upholds all alignment, non-reentrancy, stack-lifetime,
    // leave-before-deallocation, non-aliasing, initialized-`Thread`, and blockable-context
    // preconditions required by `enter_raw`.
    unsafe { enter_raw(scope) };
}

/// Drains (if outermost and non-empty) and leaves a C++ `DeferredDeleteScope`'s `OpaqueStorage`.
///
/// # Safety
///
/// The caller must ensure:
///
/// * `scope` was initialized by [`rust_deferred_delete_scope_enter`] on the current thread, has not
///   been modified outside deferred-deleter operations since, and remains live at that fixed
///   address without any aliasing Rust reference (`&` or `&mut`) for the duration of this call.
/// * Unless `scope` was nested or already detached via `detach_empty_on` or
///   `drain_and_detach_current`, the caller is on the same thread in blockable thread context
///   (`!blocking_disallowed()`), and no inner operation currently executing on this thread relies
///   on `scope` remaining active (even if `scope` is currently empty).
/// * If `scope` contains any queued objects, interrupts are enabled (once the scheduler is active
///   on the calling CPU) and no spinlocks, `ChainLockTransaction`, or locks conflicting with queued
///   object destructors are held.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rust_deferred_delete_scope_leave(scope: NonNull<DeferredDeleteScope>) {
    // SAFETY: Caller guarantees `scope` was initialized by `rust_deferred_delete_scope_enter` on
    // the current thread and remains live, unmodified, and unaliased, and upholds the
    // same-thread blockable-context, no-relying-inner-operation, interrupt, and lock preconditions.
    unsafe { leave_raw(scope) };
}

/// Enqueues `disp` for deferred destruction using its embedded `node`.
///
/// # Safety
///
/// The caller must ensure:
///
/// * `disp` is the valid, 8-byte-aligned offset-0 `Dispatcher` pointer of a concrete C++
///   dispatcher allocation (whose provenance was exposed by `rust_dispatcher_init`) whose
///   reference count has reached zero, `node` points to `disp`'s embedded, unqueued
///   [`DeferredDeleteNode`], and ownership of `disp` and `node` transfers to the deferred deletion
///   queue.
/// * The calling CPU's current `Thread` pointer is initialized (after `construct_first_thread` /
///   `create_idle_thread`) in blockable thread context (`!blocking_disallowed()`), and any
///   installed [`DeferredDeleteScope`] has no aliasing Rust references.
/// * If no [`DeferredDeleteScope`] is installed on the calling thread, interrupts are enabled (once
///   the scheduler is active on the calling CPU) and no spinlocks, `ChainLockTransaction`, or locks
///   conflicting with `disp`'s destructor are held.
///
/// # Panics
///
/// Panics in all build configurations if `blocking_disallowed()`, because enqueuing from interrupt
/// context would otherwise append to the interrupted thread's scope.
#[inline]
pub(crate) unsafe fn enqueue_dispatcher(
    disp: NonNull<Dispatcher>,
    node: NonNull<DeferredDeleteNode>,
) {
    // SAFETY: Upholds the `tag_ptr` preconditions for `DeferredDeleteKind::Dispatcher` (the
    // `VmObject` and `TestObject` requirements apply only to those kinds): caller guarantees
    // `disp` is the valid, 8-byte-aligned, uniquely owned (`refcount == 0`) offset-0 `Dispatcher`
    // pointer of a concrete C++ dispatcher allocation (whose provenance was exposed by
    // `rust_dispatcher_init`).
    let entry = unsafe { tag_ptr(disp.cast::<u8>(), DeferredDeleteKind::Dispatcher) };
    // SAFETY: Caller transfers unique ownership of `disp` (`entry`) and its embedded unqueued
    // `node`, runs on an initialized `Thread` in blockable thread context, and satisfies
    // synchronous-fallback interrupt and lock preconditions if no scope is active.
    unsafe { enqueue_entry(entry, node) };
}

/// Header placed at offset 0 of `#[cfg(ktest)]` test objects to exercise [`DeferredDeleteScope`]
/// directly from Rust unit tests.
#[cfg(ktest)]
#[repr(C, align(8))]
struct TestDeferredHeader {
    delete_node: DeferredDeleteNode,
    /// Drops and deallocates the enclosing test object once popped from a [`DeferredDeleteScope`].
    ///
    /// Safety invariant: when the enclosing object is uniquely owned (`refcount == 0`) and
    /// `delete_node` has been unlinked (with `next == UNQUEUED` in debug builds), calling
    /// `destroy(ptr)` once with the non-null untagged pointer to this `TestDeferredHeader` (at
    /// offset 0 of the allocation) on an initialized `Thread` in blockable thread context (with
    /// interrupts enabled, no conflicting locks held, and no aliasing Rust references to any
    /// installed `DeferredDeleteScope`) is sound and drops and frees the allocation.
    destroy: unsafe fn(NonNull<u8>),
}

/// Unit tests for unified deferred object destruction.
#[cfg(ktest)]
#[unittest::suite(name = "deferred_deleter")]
pub(crate) mod tests {
    use super::{
        DeferredDeleteGuard, DeferredDeleteKind, DeferredDeleteNode, DeferredDeleteScope,
        TestDeferredHeader, detach_empty_on, drain_and_detach_current,
        drain_and_leave_syscall_root, drain_current_on, enqueue_entry, enter_syscall_root,
        rust_deferred_delete_node_destroy, rust_deferred_delete_node_init,
        rust_deferred_delete_scope_enter, rust_deferred_delete_scope_leave, tag_ptr,
        try_leave_empty_syscall_root,
    };
    use crate::kernel::event::Event;
    use crate::object::{
        ChannelDispatcher, EventDispatcher, HandleOwner, KernelHandle, MessagePacket,
    };
    use crate::user_memory::UserMemory;
    use crate::vm::anonymous_page_request::AnonymousPageRequest;
    use crate::vm::arch_vm_aspace::{ARCH_MMU_FLAG_PERM_READ, ARCH_MMU_FLAG_PERM_USER};
    use crate::vm::fault::{self, flag as pf_flag};
    use crate::vm::page::VmPagePtr;
    use crate::vm::page_source::{
        MultiPageRequest, PageProvider, PageSource, PageSourceProperties, ProviderRequest,
    };
    use crate::vm::physical_page_borrowing_config::ScopedLoaningEnabled;
    use crate::vm::pmm::{self, ALLOC_FLAG_ANY};
    use crate::vm::scanner::AutoVmScannerDisable;
    use crate::vm::vm_aspace::{Type as AspaceType, VmAspace};
    use crate::vm::vm_object::{Resizability, SnapshotType, VmObjectInterface};
    use crate::vm::vm_object_paged::VmObjectPaged;
    use crate::vm::vm_object_physical::VmObjectPhysical;
    use core::cell::UnsafeCell;
    use core::mem::{DropGuard, MaybeUninit};
    use core::ptr::NonNull;
    use core::sync::atomic::{AtomicBool, AtomicU32, AtomicUsize, Ordering};
    use fbl::{HasRefCount, NameArray, Recyclable, RefCounted, RefPtr, ref_counted};
    use kalloc::{AllocError, Box};
    use pin_init::stack_pin_init;
    use unittest::{
        assert_err, assert_false, assert_ok, assert_true, expect_eq, expect_err, expect_false,
        expect_ok, expect_true, unwrap_ok, unwrap_some,
    };
    use zx_status::Status;
    use zx_types::ZX_KOID_INVALID;

    /// Returns `true` iff preemption is disabled solely by a timeslice extension (both hard
    /// disable counts are zero while `preempt_is_enabled()` is false).
    fn has_timeslice_extension_only() -> bool {
        crate::kernel::thread::preempt_disable_count() == 0
            && crate::kernel::thread::eager_resched_disable_count() == 0
            && !crate::kernel::thread::preempt_is_enabled()
    }

    /// Fixed-capacity destruction order and timeslice-extension recorder used in unit tests
    /// without heap allocation.
    struct OrderLog {
        ids: [usize; 4],
        /// Whether preemption was deferred solely by a timeslice extension during each destructor.
        /// Defaults to `false` so unrecorded slots fail closed.
        has_timeslice_extension: [bool; 4],
        len: usize,
    }

    impl OrderLog {
        /// Creates an empty `OrderLog`.
        const fn new() -> Self {
            Self { ids: [0; 4], has_timeslice_extension: [false; 4], len: 0 }
        }

        /// Appends `id` and whether preemption was deferred solely by a timeslice extension during
        /// its destructor if capacity remains.
        fn push(&mut self, id: usize, has_timeslice_extension: bool) {
            if self.len < self.ids.len() {
                self.ids[self.len] = id;
                self.has_timeslice_extension[self.len] = has_timeslice_extension;
                self.len += 1;
            }
        }
    }

    /// Returns `true` if the calling thread currently has an installed `DeferredDeleteScope`.
    pub(crate) fn has_active_scope() -> bool {
        // SAFETY: Kernel unit tests run on an initialized `Thread` in blockable thread context.
        unsafe { super::has_active_scope() }
    }

    /// Reference-counted test node that records its destruction order, optionally holds a child
    /// `RefPtr<ChainNode>` to form deep graphs, and allocates a 512-byte stack buffer inside
    /// `Drop` to verify $O(1)$ stack usage.
    #[repr(C, align(8))]
    struct ChainNode {
        header: TestDeferredHeader,
        ref_count: RefCounted,
        id: usize,
        destroyed_counter: NonNull<AtomicUsize>,
        order_log: Option<NonNull<OrderLog>>,
        child: Option<RefPtr<ChainNode>>,
    }

    impl ChainNode {
        /// Destroys and frees a heap-allocated `ChainNode` once popped from the deferred scope.
        ///
        /// # Safety
        ///
        /// The caller must ensure `raw` was allocated via `Box::into_non_null` in
        /// [`ChainNode::allocate`], and the calling CPU's current `Thread` pointer is initialized
        /// in blockable thread context with interrupts enabled, no conflicting locks held, and no
        /// aliasing Rust references (`&` or `&mut`) to any installed `DeferredDeleteScope` (since
        /// dropping `child` calls `ChainNode::recycle` -> `enqueue_entry`).
        unsafe fn destroy_raw(raw: NonNull<u8>) {
            // SAFETY: `raw` is a `Box<ChainNode>` whose `header` is at offset 0.
            let boxed = unsafe { Box::from_raw(raw.cast::<Self>().as_ptr()) };
            drop(boxed);
        }

        /// Allocates a new `RefPtr<ChainNode>`.
        fn new_ref(
            id: usize,
            destroyed_counter: &AtomicUsize,
            order_log: Option<NonNull<OrderLog>>,
            child: Option<RefPtr<ChainNode>>,
        ) -> RefPtr<Self> {
            // SAFETY: `ref_count` is freshly constructed by `RefCounted::new()` and not yet
            // adopted.
            unsafe {
                RefPtr::try_new(Self {
                    header: TestDeferredHeader {
                        delete_node: DeferredDeleteNode::new(),
                        destroy: Self::destroy_raw,
                    },
                    ref_count: RefCounted::new(),
                    id,
                    destroyed_counter: NonNull::from(destroyed_counter),
                    order_log,
                    child,
                })
            }
            .expect("ChainNode allocation should succeed")
        }

        /// Consumes `self` on stack-heavy frame so recursive destruction of a deep chain would
        /// deterministically overflow the 8 KiB kernel stack.
        #[inline(never)]
        fn burn_stack_and_record(&mut self) {
            let mut stack_frame = [0xA5u8; 512];
            stack_frame[0] = self.id as u8;
            core::hint::black_box(&mut stack_frame);

            // SAFETY: `destroyed_counter` outlives all nodes created in the enclosing test.
            unsafe { self.destroyed_counter.as_ref() }.fetch_add(1, Ordering::Relaxed);
            if let Some(mut log_ptr) = self.order_log {
                // SAFETY: Single-threaded test owns `order_log` and no aliasing reference is held
                // while draining.
                let log = unsafe { log_ptr.as_mut() };
                log.push(self.id, has_timeslice_extension_only());
            }
        }
    }

    impl Drop for ChainNode {
        fn drop(&mut self) {
            self.burn_stack_and_record();
            // Dropping `self.child` here triggers `ChainNode::recycle` for the next node!
        }
    }

    impl HasRefCount for ChainNode {
        fn ref_count(&self) -> &RefCounted {
            &self.ref_count
        }
    }

    // SAFETY: `allocate` returns heap storage via `Box::try_new`, and `recycle` transfers
    // ownership to `DeferredDeleteScope`, which invokes `ChainNode::destroy_raw` (`Box::from_raw`)
    // via `destroy_entry` on an initialized `Thread` in blockable thread context with interrupts
    // enabled, no conflicting locks held, and no aliasing Rust references to any installed
    // `DeferredDeleteScope`.
    unsafe impl Recyclable for ChainNode {
        fn allocate(value: Self) -> Result<NonNull<Self>, AllocError> {
            let boxed = Box::try_new(value)?;
            Ok(Box::into_non_null(boxed))
        }

        unsafe fn recycle(ptr: NonNull<Self>) {
            // SAFETY: Upholds the `tag_ptr` preconditions for `DeferredDeleteKind::TestObject`
            // (the `Dispatcher` and `VmObject` requirements apply only to those kinds).
            // `ChainNode` is `#[repr(C, align(8))]`, so `ptr` is 8-byte aligned and has an
            // initialized `TestDeferredHeader` at offset 0 whose `destroy` (`Self::destroy_raw`)
            // frees the `Box` made by `allocate`, and `recycle` holds unique ownership
            // (`refcount == 0`) of the live object.
            let entry = unsafe { tag_ptr(ptr.cast::<u8>(), DeferredDeleteKind::TestObject) };
            // SAFETY: `ptr` is uniquely owned (`refcount == 0`) and `header.delete_node` is its
            // embedded node within the live `ChainNode` allocation.
            let node =
                unsafe { NonNull::new_unchecked(&raw mut (*ptr.as_ptr()).header.delete_node) };
            // SAFETY: `entry` is a valid tagged `ChainNode` pointer with embedded `node`,
            // ownership of `ptr` and `node` transfers to `enqueue_entry`, and tests run on an
            // initialized `Thread` in blockable thread context with interrupts enabled, no
            // conflicting locks held, and no aliasing Rust references (`&` or `&mut`) to any
            // installed `DeferredDeleteScope`.
            unsafe {
                enqueue_entry(entry, node);
            }
        }
    }

    /// Verifies that `DeferredDeleteGuard` defers destruction until unwind in FIFO order.
    #[test]
    fn deferred_until_scope_unwinds_fifo() {
        expect_false!(has_active_scope());

        let destroyed = AtomicUsize::new(0);
        let mut order = OrderLog::new();
        let order_ptr = NonNull::from_mut(&mut order);

        {
            let mut scope = MaybeUninit::<DeferredDeleteScope>::uninit();
            // SAFETY: Upholds the `DeferredDeleteGuard::enter` preconditions: `scope` is fresh
            // stack storage that is not active on any thread; kernel unit tests run on an
            // initialized `Thread` in blockable thread context; and `_guard` is dropped normally
            // at block exit (not leaked), before `scope`, on the same thread with interrupts
            // enabled and no locks held.
            let _guard = unsafe { DeferredDeleteGuard::enter(&mut scope) };
            expect_true!(has_active_scope());

            let a = ChainNode::new_ref(1, &destroyed, Some(order_ptr), None);
            let b = ChainNode::new_ref(2, &destroyed, Some(order_ptr), None);
            let c = ChainNode::new_ref(3, &destroyed, Some(order_ptr), None);

            drop(a);
            drop(b);
            drop(c);

            // None of the destructors should have run yet while the scope is still on the stack.
            expect_eq!(destroyed.load(Ordering::Relaxed), 0);
        }

        expect_false!(has_active_scope());
        expect_eq!(destroyed.load(Ordering::Relaxed), 3);
        expect_eq!(order.len, 3);
        expect_eq!(order.ids[0], 1);
        expect_eq!(order.ids[1], 2);
        expect_eq!(order.ids[2], 3);
    }

    /// Verifies that destroying a 2,000-deep chain in a scope uses flat stack space.
    #[test]
    fn deep_chain_in_scope_does_not_overflow_stack() {
        const DEPTH: usize = 2000;
        let destroyed = AtomicUsize::new(0);

        let mut head: Option<RefPtr<ChainNode>> = None;
        for id in (0..DEPTH).rev() {
            head = Some(ChainNode::new_ref(id, &destroyed, None, head));
        }

        {
            let mut scope = MaybeUninit::<DeferredDeleteScope>::uninit();
            // SAFETY: Upholds the `DeferredDeleteGuard::enter` preconditions: `scope` is fresh
            // stack storage that is not active on any thread; kernel unit tests run on an
            // initialized `Thread` in blockable thread context; and `_guard` is dropped normally
            // at block exit (not leaked), before `scope`, on the same thread with interrupts
            // enabled and no locks held.
            let _guard = unsafe { DeferredDeleteGuard::enter(&mut scope) };
            drop(head);
            // Even the root node has not been destroyed yet!
            expect_eq!(destroyed.load(Ordering::Relaxed), 0);
        }

        expect_eq!(destroyed.load(Ordering::Relaxed), DEPTH);
        expect_false!(has_active_scope());
    }

    /// Verifies synchronous iterative fallback when no `DeferredDeleteScope` is active.
    #[test]
    fn missing_scope_falls_back_to_synchronous_iterative_drain() {
        assert_true!(!has_active_scope());

        const DEPTH: usize = 2000;
        let destroyed = AtomicUsize::new(0);

        let mut head: Option<RefPtr<ChainNode>> = None;
        for id in (0..DEPTH).rev() {
            head = Some(ChainNode::new_ref(id, &destroyed, None, head));
        }

        drop(head);
        // Synchronous fallback must have drained every node before `drop(head)` returned.
        expect_eq!(destroyed.load(Ordering::Relaxed), DEPTH);
        expect_false!(has_active_scope());
    }

    /// Verifies that nested scopes defer destruction to the outermost scope.
    #[test]
    fn nested_scopes_defer_to_outermost_scope() {
        let destroyed = AtomicUsize::new(0);
        let mut order = OrderLog::new();
        let order_ptr = NonNull::from_mut(&mut order);

        {
            let mut outer_scope = MaybeUninit::<DeferredDeleteScope>::uninit();
            // SAFETY: Upholds the `DeferredDeleteGuard::enter` preconditions: `outer_scope` is
            // fresh stack storage that is not active on any thread; kernel unit tests run on an
            // initialized `Thread` in blockable thread context; and `_outer` is dropped normally
            // at block exit (not leaked), before `outer_scope`, on the same thread with
            // interrupts enabled and no locks held.
            let _outer = unsafe { DeferredDeleteGuard::enter(&mut outer_scope) };
            let outer_a = ChainNode::new_ref(10, &destroyed, Some(order_ptr), None);
            drop(outer_a);

            {
                let mut inner_scope = MaybeUninit::<DeferredDeleteScope>::uninit();
                // SAFETY: Upholds the `DeferredDeleteGuard::enter` preconditions in the same way
                // as `_outer` above, with `inner_scope` as the fresh storage. `inner_scope` is
                // nested, so dropping `_inner` at block exit destroys nothing.
                let _inner = unsafe { DeferredDeleteGuard::enter(&mut inner_scope) };
                let inner_b = ChainNode::new_ref(20, &destroyed, Some(order_ptr), None);
                drop(inner_b);
                expect_eq!(destroyed.load(Ordering::Relaxed), 0);
            }

            // Leaving `_inner` must NOT have drained `outer_a` or `inner_b`.
            expect_eq!(destroyed.load(Ordering::Relaxed), 0);
            expect_true!(has_active_scope());

            let outer_c = ChainNode::new_ref(30, &destroyed, Some(order_ptr), None);
            drop(outer_c);
            expect_eq!(destroyed.load(Ordering::Relaxed), 0);
        }

        expect_false!(has_active_scope());
        expect_eq!(destroyed.load(Ordering::Relaxed), 3);
        expect_eq!(order.len, 3);
        expect_eq!(order.ids[0], 10);
        expect_eq!(order.ids[1], 20);
        expect_eq!(order.ids[2], 30);
    }

    /// Verifies `drain_and_detach_current` drains transitive items and detaches cleanly.
    #[test]
    fn drain_and_detach_current_drains_and_unlinks_cleanly() {
        let destroyed = AtomicUsize::new(0);

        {
            let mut scope = MaybeUninit::<DeferredDeleteScope>::uninit();
            // SAFETY: Upholds the `DeferredDeleteGuard::enter` preconditions: `scope` is fresh
            // stack storage that is not active on any thread; kernel unit tests run on an
            // initialized `Thread` in blockable thread context; and `_guard` is dropped normally
            // at block exit (not leaked), before `scope`, on the same thread. By then
            // `drain_and_detach_current` below has detached `scope`, so that drop is a no-op.
            let _guard = unsafe { DeferredDeleteGuard::enter(&mut scope) };
            let child = ChainNode::new_ref(2, &destroyed, None, None);
            let parent = ChainNode::new_ref(1, &destroyed, None, Some(child));
            drop(parent);
            expect_eq!(destroyed.load(Ordering::Relaxed), 0);

            // SAFETY: Upholds the `drain_and_detach_current` preconditions: the test thread is in
            // blockable thread context with interrupts enabled and no locks held; `scope` is
            // reached only through `_guard`'s raw pointer and stays live and unmodified until
            // `_guard` is dropped at block exit; and the rest of this test releases no
            // deferred-delete object while interrupts are disabled or a lock is held.
            unsafe { drain_and_detach_current() };
            expect_eq!(destroyed.load(Ordering::Relaxed), 2);
            expect_false!(has_active_scope());
            // `_guard`'s `Drop` runs at block exit while `scope` remains live and unaliased, and
            // must cleanly no-op.
        }

        expect_false!(has_active_scope());

        // When no objects are queued (either with no scope installed or an empty scope),
        // `drain_and_detach_current` is valid with interrupts disabled (matching
        // `secondary_cpu_entry` calling `current_exit`).
        let no_scope_while_irq_disabled = {
            let _irqd = crate::arch_rs::InterruptDisableGuard::new();
            // SAFETY: Upholds the `drain_and_detach_current` preconditions: the test thread is in
            // blockable thread context; no scope is installed, so nothing is queued and the
            // interrupt and lock requirements for draining are vacuous; and nothing is released
            // while `_irqd` keeps interrupts disabled.
            unsafe { drain_and_detach_current() };
            has_active_scope()
        };
        expect_false!(no_scope_while_irq_disabled);

        {
            let mut empty_scope = MaybeUninit::<DeferredDeleteScope>::uninit();
            // SAFETY: Upholds the `DeferredDeleteGuard::enter` preconditions in the same way as
            // the first scope of this test, with `empty_scope` as the fresh storage. It is
            // detached below while still empty, so dropping `_guard` at block exit is a no-op.
            let _guard = unsafe { DeferredDeleteGuard::enter(&mut empty_scope) };
            let active_after_detach = {
                let _irqd = crate::arch_rs::InterruptDisableGuard::new();
                // SAFETY: Upholds the `drain_and_detach_current` preconditions as in the no-scope
                // case above, except that `empty_scope` is installed: it holds nothing, is
                // reached only through `_guard`'s raw pointer, and stays live and unmodified
                // until `_guard` is dropped.
                unsafe { drain_and_detach_current() };
                has_active_scope()
            };
            expect_false!(active_after_detach);
        }

        expect_false!(has_active_scope());
    }

    /// Verifies split drain/detach helpers and C++ `OpaqueStorage` FFI entry points.
    #[test]
    fn ffi_storage_and_split_drain_detach_helpers() {
        expect_false!(has_active_scope());

        let mut node_storage = MaybeUninit::<DeferredDeleteNode>::uninit();
        rust_deferred_delete_node_init(&mut node_storage);
        // SAFETY: Upholds the `rust_deferred_delete_node_destroy` preconditions:
        // `rust_deferred_delete_node_init` initialized `node_storage` to `UNQUEUED`, it was never
        // linked into any `DeferredDeleteScope`, and it is not accessed again.
        unsafe { rust_deferred_delete_node_destroy(&mut node_storage) };

        let destroyed = AtomicUsize::new(0);
        let mut scope_storage = MaybeUninit::<DeferredDeleteScope>::uninit();
        let scope_ptr = NonNull::from_mut(&mut scope_storage).cast::<DeferredDeleteScope>();
        // SAFETY: Upholds the `rust_deferred_delete_scope_enter` preconditions: `scope_ptr` comes
        // from `&mut scope_storage`, so it is aligned and writable; the storage is not active on
        // any thread and is not referenced again, so it stays live, unmodified, and unaliased
        // until the matching `rust_deferred_delete_scope_leave` below, which is always reached;
        // and the test thread is an initialized `Thread` in blockable thread context.
        unsafe { rust_deferred_delete_scope_enter(scope_ptr) };
        expect_true!(has_active_scope());

        let a = ChainNode::new_ref(1, &destroyed, None, None);
        drop(a);
        expect_eq!(destroyed.load(Ordering::Relaxed), 0);

        // Empty the queue with `drain_current_on`, which keeps `scope_ptr` installed.
        let current = crate::kernel::thread::current_get();
        // SAFETY: Upholds the `drain_current_on` preconditions: `current` is this initialized
        // `Thread` in blockable thread context, the installed scope is reached only through
        // `scope_ptr`, and interrupts are enabled with no locks held.
        let (current, active_scope) = unsafe { drain_current_on(current) };
        expect_eq!(destroyed.load(Ordering::Relaxed), 1);
        expect_true!(has_active_scope());
        assert_true!(active_scope == Some(scope_ptr));

        // Unlink the now-empty scope with `detach_empty_on`; `scope_leave` then no-ops.
        if let Some(active) = active_scope {
            // SAFETY: Upholds the `detach_empty_on` preconditions: `current` and `active` were
            // returned by `drain_current_on` above; the scope was emptied and stays live,
            // unmodified, and unaliased until `rust_deferred_delete_scope_leave` below; and
            // nothing is released until another scope is installed below.
            unsafe { detach_empty_on(current, active) };
        }
        expect_false!(has_active_scope());
        // SAFETY: Upholds the `rust_deferred_delete_scope_leave` preconditions:
        // `rust_deferred_delete_scope_enter` initialized `scope_ptr` on this thread and it is
        // still live, unmodified outside deferred-deleter operations, and unaliased. It was
        // detached above with nothing queued, so the context requirements are vacuous.
        unsafe { rust_deferred_delete_scope_leave(scope_ptr) };

        // Also verify `drain_and_detach_current` over an active FFI scope.
        // SAFETY: Upholds the `rust_deferred_delete_scope_enter` preconditions as for the first
        // call above; the leave just above left `scope_ptr` inactive.
        unsafe { rust_deferred_delete_scope_enter(scope_ptr) };
        let b = ChainNode::new_ref(2, &destroyed, None, None);
        drop(b);
        expect_eq!(destroyed.load(Ordering::Relaxed), 1);
        // SAFETY: Upholds the `drain_and_detach_current` preconditions: blockable thread context
        // with interrupts enabled and no locks held; the installed scope is reached only through
        // `scope_ptr` and stays live and unmodified until `rust_deferred_delete_scope_leave`
        // below; and nothing is released before the test returns.
        unsafe { drain_and_detach_current() };
        expect_eq!(destroyed.load(Ordering::Relaxed), 2);
        expect_false!(has_active_scope());
        // SAFETY: Upholds the `rust_deferred_delete_scope_leave` preconditions as for the first
        // call above: `drain_and_detach_current` detached `scope_ptr` with nothing queued.
        unsafe { rust_deferred_delete_scope_leave(scope_ptr) };
    }

    /// Returns a channel endpoint whose message queue owns the only handle to a fresh
    /// `EventDispatcher`, together with a reference to that event. The opposite endpoint is
    /// already closed and destroyed.
    ///
    /// Closing an endpoint's last *handle* leaves its queued messages in place; only the
    /// `ChannelDispatcher` destructor destroys them and closes the handles they carry. The
    /// returned event's handle count dropping from 1 to 0 therefore observes exactly when the
    /// returned endpoint is destroyed.
    pub(crate) fn channel_owning_event_handle()
    -> Result<(KernelHandle<ChannelDispatcher>, RefPtr<EventDispatcher>), Status> {
        let (event_handle, event_rights) = EventDispatcher::create()?;
        let event = event_handle.dispatcher().clone();
        let event_owner = HandleOwner::make(event_handle, event_rights).ok_or(Status::NO_MEMORY)?;

        let (channel, peer, _rights) = ChannelDispatcher::create()?;
        let mut msg = MessagePacket::create_from_kernel(&[0u8; 4], 1)?;
        // SAFETY: `msg` was allocated with `num_handles = 1`, so `handles_mut()` points to one
        // valid, aligned handle slot.
        unsafe {
            msg.handles_mut().write(event_owner.release().as_ptr().cast());
        }
        msg.set_owns_handles(true);
        // Writing through `peer` queues the message on `channel`.
        peer.dispatcher().write(ZX_KOID_INVALID, msg)?;
        // No scope is active, so `peer` is destroyed here and `channel` holds the only reference
        // to its own endpoint.
        drop(peer);
        Ok((channel, event))
    }

    /// Verifies that a `Dispatcher` dropped under a scope is destroyed exactly at scope exit.
    #[test]
    fn dispatcher_destroyed_when_scope_unwinds() {
        expect_false!(has_active_scope());

        let (channel, event) = unwrap_ok!(channel_owning_event_handle());
        expect_eq!(event.current_handle_count(), 1);

        {
            let mut scope = MaybeUninit::<DeferredDeleteScope>::uninit();
            // SAFETY: `_guard` is dropped normally at block exit (not leaked) on the same thread in
            // blockable thread context with interrupts enabled and no locks held.
            let _guard = unsafe { DeferredDeleteGuard::enter(&mut scope) };

            drop(channel);

            // The last reference to the `ChannelDispatcher` is gone, but its destructor (which
            // closes the queued event handle) must not run while the scope is active.
            expect_eq!(event.current_handle_count(), 1);
        }

        // Leaving the scope destroyed the `ChannelDispatcher`.
        expect_eq!(event.current_handle_count(), 0);
        expect_false!(has_active_scope());
    }

    /// Verifies the no-scope synchronous fallback for `DeferredDeleteKind::Dispatcher`.
    #[test]
    fn dispatcher_without_scope_destroyed_synchronously() {
        // With no scope active, dropping the last reference must destroy the `Dispatcher` before
        // the drop returns.
        assert_false!(has_active_scope());

        let (channel, event) = unwrap_ok!(channel_owning_event_handle());
        expect_eq!(event.current_handle_count(), 1);

        drop(channel);
        expect_eq!(event.current_handle_count(), 0);
        expect_false!(has_active_scope());
    }

    /// Verifies that waiting on a page request destroys what the calling thread has queued.
    #[test]
    fn page_request_wait_drains_scope() {
        // A page provider may take arbitrarily long to respond, so `PageRequest::wait` drains the
        // active scope before it blocks instead of holding queued objects for the whole wait.
        assert_false!(has_active_scope());
        const PAGE_SIZE: u64 = page::SIZE as u64;

        // Decommitting a page of a contiguous VMO loans it out, so faulting it back in needs a
        // page request. The contiguous VMO's page provider services the request on the waiting
        // thread, so the wait below completes without help from another thread.
        let _scanner_disable = AutoVmScannerDisable::new();
        let _loaning_enabled = ScopedLoaningEnabled::new(true);
        // Declared before `vmo` so that the request is dropped after it.
        stack_pin_init!(let page_request = MultiPageRequest::new());
        let vmo = unwrap_ok!(VmObjectPaged::create_contiguous(ALLOC_FLAG_ANY, 4 * PAGE_SIZE, 0));
        assert_ok!(vmo.decommit_range(0, PAGE_SIZE));
        // SAFETY: `page_request` holds no active request, and it is waited on below (or canceled
        // when dropped on an early return) before `vmo` is used with another request.
        let status = unsafe { vmo.get_page(0, fault::flag::SW_FAULT, Some(page_request.as_ref())) };
        assert_err!(status.map(|_| ()), Status::SHOULD_WAIT);

        let (channel, event) = unwrap_ok!(channel_owning_event_handle());
        {
            let mut scope = MaybeUninit::<DeferredDeleteScope>::uninit();
            // SAFETY: `scope` is fresh stack storage that is not active on any thread, and
            // `_guard` is dropped normally at block exit (not leaked) on the same thread in
            // blockable thread context with interrupts enabled and no locks held.
            let _guard = unsafe { DeferredDeleteGuard::enter(&mut scope) };

            drop(channel);
            // The `ChannelDispatcher` is queued on `scope`, not yet destroyed.
            expect_eq!(event.current_handle_count(), 1);

            expect_ok!(page_request.as_ref().wait(false));

            // The wait destroyed the queued `ChannelDispatcher` (closing the event handle it
            // owned) while `scope` is still installed.
            expect_true!(has_active_scope());
            expect_eq!(event.current_handle_count(), 0);
        }
        expect_false!(has_active_scope());
    }

    /// Verifies the `Thread`-embedded syscall root scope defers destruction until it is left.
    #[test]
    fn syscall_root_scope_defers_until_left() {
        // Objects dropped while the root scope is installed are held until it is left, the empty
        // fast path detaches without draining, and the scope can be reinstalled afterwards.
        assert_false!(has_active_scope());
        let destroyed = AtomicUsize::new(0);
        // Only this thread touches `destroyed`, so `Relaxed` suffices.
        let destroyed_count = || destroyed.load(Ordering::Relaxed);

        // Empty scope: the fast path detaches it and returns the current thread pointer.
        // SAFETY: Upholds the `enter_syscall_root` preconditions: kernel unit tests run on an
        // initialized `Thread` in blockable thread context with no scope active (asserted above),
        // nothing references the thread's embedded root scope, and `try_leave_empty_syscall_root`
        // detaches it below.
        let current = unsafe { enter_syscall_root() };
        expect_eq!(current, crate::kernel::thread::current_get());
        expect_true!(has_active_scope());
        // SAFETY: Upholds the `try_leave_empty_syscall_root` preconditions: `enter_syscall_root`
        // installed the root scope just above, it is still installed and unaliased, and this test
        // runs in blockable thread context.
        let left_empty = unsafe { try_leave_empty_syscall_root() };
        assert_true!(matches!(left_empty, Ok(t) if t == current));
        assert_false!(has_active_scope());

        // Non-empty scope: the fast path declines, and the drain destroys the queued objects
        // (including the child dropped by the parent's destructor) before detaching.
        // SAFETY: Upholds the `enter_syscall_root` preconditions as above; the previous root scope
        // was detached (asserted above), and `try_leave_empty_syscall_root` /
        // `drain_and_leave_syscall_root` detach it below.
        let _ = unsafe { enter_syscall_root() };
        let child = ChainNode::new_ref(2, &destroyed, None, None);
        let parent = ChainNode::new_ref(1, &destroyed, None, Some(child));
        drop(parent);
        expect_eq!(destroyed_count(), 0);
        // SAFETY: Upholds the `try_leave_empty_syscall_root` preconditions: `enter_syscall_root`
        // installed the root scope just above, it is still installed and unaliased, and this test
        // runs in blockable thread context.
        let leave_result = unsafe { try_leave_empty_syscall_root() };
        expect_true!(leave_result.is_err());
        expect_true!(has_active_scope());
        expect_eq!(destroyed_count(), 0);
        if let Err(pending) = leave_result {
            // SAFETY: Upholds the `drain_and_leave_syscall_root` preconditions: `pending` was just
            // returned by `try_leave_empty_syscall_root` with no intervening deferred-deleter
            // operations, in blockable thread context with interrupts enabled and no locks held.
            let drained_thread = unsafe { drain_and_leave_syscall_root(pending) };
            expect_eq!(drained_thread, current);
        }
        expect_eq!(destroyed_count(), 2);
        assert_false!(has_active_scope());

        // Re-entering after a drained non-empty scope reinitializes `head` and `tail` cleanly even
        // though `drain_and_leave_syscall_root` leaves `tail` stale.
        // SAFETY: Upholds the `enter_syscall_root` preconditions as above; the drained root scope
        // was detached (asserted above), and `try_leave_empty_syscall_root` /
        // `drain_and_leave_syscall_root` detach it below.
        let reentered = unsafe { enter_syscall_root() };
        expect_eq!(reentered, current);
        let extra = ChainNode::new_ref(3, &destroyed, None, None);
        drop(extra);
        expect_eq!(destroyed_count(), 2);
        // SAFETY: Upholds the `try_leave_empty_syscall_root` preconditions: `enter_syscall_root`
        // installed the root scope just above, it is still installed and unaliased, and this test
        // runs in blockable thread context.
        if let Err(pending) = unsafe { try_leave_empty_syscall_root() } {
            // SAFETY: Upholds the `drain_and_leave_syscall_root` preconditions: `pending` was just
            // returned by `try_leave_empty_syscall_root` with no intervening deferred-deleter
            // operations, in blockable thread context with interrupts enabled and no locks held.
            let drained_thread = unsafe { drain_and_leave_syscall_root(pending) };
            expect_eq!(drained_thread, current);
        } else {
            expect_true!(false);
        }
        expect_eq!(destroyed_count(), 3);
        expect_false!(has_active_scope());
    }

    /// Verifies unified deferred destruction of VMOs and dispatchers in one scope.
    #[test]
    fn unified_vmo_and_dispatcher_deferred_destruction() {
        assert_false!(has_active_scope());
        const CHAIN_LEN: usize = 256;
        const PAGE_SIZE: u64 = page::SIZE as u64;

        // Create two `VmObjectPaged` COW clones while retaining `root_paged` to observe child
        // removal: one kept as `RefPtr<VmObject>` (`<VmObject as Recyclable>::recycle`) and one
        // downcast to `RefPtr<VmObjectPaged>` (`<VmObjectPaged as Recyclable>::recycle`).
        let root_paged = unwrap_ok!(VmObjectPaged::create(ALLOC_FLAG_ANY, 0, PAGE_SIZE));
        let paged_clone = unwrap_ok!(root_paged.create_clone(
            Resizability::NonResizable,
            SnapshotType::Full,
            0,
            PAGE_SIZE,
            false,
        ));
        let typed_paged_clone =
            unwrap_some!(VmObject::downcast_paged(unwrap_ok!(root_paged.create_clone(
                Resizability::NonResizable,
                SnapshotType::Full,
                0,
                PAGE_SIZE,
                false,
            ))));
        expect_eq!(root_paged.vmo().num_children(), 2);

        // Build a 256-deep `VmObjectPhysical` child-slice chain where each slice holds a `RefPtr`
        // to its parent (`VmObjectPhysical::parent`), keeping all 256 slices alive until
        // `tip_phys` is dropped, plus a direct child slice held at static type
        // `RefPtr<VmObjectPhysical>` to exercise `<VmObjectPhysical as Recyclable>::recycle` inside
        // the active scope.
        let (vm_page, pa) = unwrap_ok!(pmm::alloc_page(0));
        // MUST remain declared before `root_phys` and `tip_phys` so LIFO drop order destroys all
        // `VmObjectPhysical` references to `pa` before returning `vm_page` to the PMM (including on
        // early `unwrap_ok!` returns).
        let _free_vm_page = zr::defer(move || {
            // SAFETY: `vm_page` was allocated via `pmm::alloc_page` above and all
            // `VmObjectPhysical` references to `pa` declared after `_free_vm_page` have already
            // been destroyed.
            unsafe { pmm::free_page(vm_page) };
        });
        let root_phys = unwrap_ok!(VmObjectPhysical::create(pa, page::SIZE));
        let mut tip_phys = VmObjectPhysical::into_vm_object(root_phys.clone());
        for _ in 0..CHAIN_LEN {
            tip_phys = unwrap_ok!(tip_phys.create_child_slice(0, PAGE_SIZE, false));
        }
        let typed_phys_slice = {
            let slice = unwrap_ok!(root_phys.create_child_slice(0, PAGE_SIZE, false));
            RefPtr::from_ref(unwrap_some!(slice.as_physical()))
        };
        expect_eq!(root_phys.vmo().num_children(), 2);

        // Build a channel endpoint whose queued message owns the sole handle to `event` so
        // `event.current_handle_count()` observes exact dispatcher destruction timing alongside
        // the VMOs in one scope.
        let (channel, event) = unwrap_ok!(channel_owning_event_handle());
        expect_eq!(event.current_handle_count(), 1);

        {
            let mut scope = MaybeUninit::<DeferredDeleteScope>::uninit();
            // SAFETY: `guard` is dropped normally at block exit (not leaked) on the same thread in
            // blockable thread context with interrupts enabled and no locks held.
            let guard = unsafe { DeferredDeleteGuard::enter(&mut scope) };
            drop(paged_clone);
            drop(typed_paged_clone);
            drop(tip_phys);
            drop(typed_phys_slice);
            drop(channel);
            // While still inside `guard`, the VMOs and channel dispatcher are queued on the
            // unified scope and none of their destructors have run yet.
            // SAFETY: `guard.0` remains initialized and owned by the current thread.
            expect_true!(unsafe { DeferredDeleteScope::head_slot(guard.0).read() }.is_some());
            expect_eq!(root_paged.vmo().num_children(), 2);
            expect_eq!(root_phys.vmo().num_children(), 2);
            expect_eq!(event.current_handle_count(), 1);
        }

        expect_false!(has_active_scope());
        expect_eq!(root_paged.vmo().num_children(), 0);
        expect_eq!(root_phys.vmo().num_children(), 0);
        expect_eq!(event.current_handle_count(), 0);

        // Also verify dropping base and concrete-typed `VmObjectPaged` clones and
        // `VmObjectPhysical` slices with no entry-point `DeferredDeleteScope` installed:
        // `enqueue_without_scope` installs a temporary scope so parent `RefPtr` drops in
        // `rehome_children_on_destroy` and `VmObjectPhysical::destroy_deferred` still enqueue
        // iteratively and complete synchronously.
        let fallback_paged_clone = unwrap_ok!(root_paged.create_clone(
            Resizability::NonResizable,
            SnapshotType::Full,
            0,
            PAGE_SIZE,
            false,
        ));
        let fallback_typed_paged_clone =
            unwrap_some!(VmObject::downcast_paged(unwrap_ok!(root_paged.create_clone(
                Resizability::NonResizable,
                SnapshotType::Full,
                0,
                PAGE_SIZE,
                false,
            ))));
        expect_eq!(root_paged.vmo().num_children(), 2);
        let mut fallback_tip_phys = VmObjectPhysical::into_vm_object(root_phys.clone());
        for _ in 0..CHAIN_LEN {
            fallback_tip_phys =
                unwrap_ok!(fallback_tip_phys.create_child_slice(0, PAGE_SIZE, false));
        }
        let fallback_typed_phys_slice = {
            let slice = unwrap_ok!(root_phys.create_child_slice(0, PAGE_SIZE, false));
            RefPtr::from_ref(unwrap_some!(slice.as_physical()))
        };
        expect_eq!(root_phys.vmo().num_children(), 2);

        expect_false!(has_active_scope());
        drop(fallback_paged_clone);
        expect_false!(has_active_scope());
        expect_eq!(root_paged.vmo().num_children(), 1);
        drop(fallback_typed_paged_clone);
        expect_false!(has_active_scope());
        expect_eq!(root_paged.vmo().num_children(), 0);
        drop(fallback_tip_phys);
        expect_false!(has_active_scope());
        expect_eq!(root_phys.vmo().num_children(), 1);
        drop(fallback_typed_phys_slice);
        expect_false!(has_active_scope());
        expect_eq!(root_phys.vmo().num_children(), 0);

        drop(root_paged);
        drop(root_phys);
    }

    /// Verifies `AnonymousPageRequest::allocate` drains queued `VmObject`s before blocking on PMM.
    #[test]
    fn anonymous_page_request_allocate_drains_scope() {
        assert_false!(has_active_scope());
        const PAGE_SIZE: u64 = page::SIZE as u64;

        let root_paged = unwrap_ok!(VmObjectPaged::create(ALLOC_FLAG_ANY, 0, PAGE_SIZE));
        {
            let mut scope = MaybeUninit::<DeferredDeleteScope>::uninit();
            // SAFETY: `scope` is fresh stack storage that is not active on any thread, and
            // `_guard` is dropped normally at block exit (not leaked) on the same thread in
            // blockable thread context with interrupts enabled and no locks held.
            let _guard = unsafe { DeferredDeleteGuard::enter(&mut scope) };

            let clone = unwrap_ok!(root_paged.create_clone(
                Resizability::NonResizable,
                SnapshotType::Full,
                0,
                PAGE_SIZE,
                false,
            ));
            expect_eq!(root_paged.vmo().num_children(), 1);
            drop(clone);
            expect_eq!(root_paged.vmo().num_children(), 1);

            let mut req = AnonymousPageRequest::new();
            req.make_active();
            expect_ok!(req.allocate(false));

            // `AnonymousPageRequest::allocate` drained the queued VMO while leaving `scope`
            // installed on the calling thread.
            expect_eq!(root_paged.vmo().num_children(), 0);
            expect_true!(has_active_scope());
        }
        expect_false!(has_active_scope());
        drop(root_paged);
    }

    /// Verifies `page_fault_internal` drains only on wait, not on non-waiting faults.
    #[test]
    fn page_fault_internal_drains_only_on_wait() {
        assert_false!(has_active_scope());
        const PAGE_SIZE: u64 = page::SIZE as u64;

        let _scanner_disable = AutoVmScannerDisable::new();
        let _loaning_enabled = ScopedLoaningEnabled::new(true);
        let root_paged = unwrap_ok!(VmObjectPaged::create(ALLOC_FLAG_ANY, 0, PAGE_SIZE));
        let contig = unwrap_ok!(VmObjectPaged::create_contiguous(ALLOC_FLAG_ANY, 4 * PAGE_SIZE, 0));
        assert_ok!(contig.decommit_range(0, PAGE_SIZE));

        let user = DropGuard::new(
            unwrap_some!(VmAspace::create(
                AspaceType::User,
                &const { NameArray::from_bytes(b"dd_pf_drain") },
            )),
            |aspace| {
                let _ = aspace.destroy();
            },
        );
        let mapping = unwrap_ok!(unwrap_some!(user.root_vmar()).create_vm_mapping_no_overwrite(
            0,
            page::SIZE,
            0,
            0,
            VmObjectPaged::into_vm_object(root_paged.clone()),
            0,
            ARCH_MMU_FLAG_PERM_READ | ARCH_MMU_FLAG_PERM_USER,
        ));
        let contig_mapping =
            unwrap_ok!(unwrap_some!(user.root_vmar()).create_vm_mapping_no_overwrite(
                0,
                page::SIZE,
                0,
                0,
                VmObjectPaged::into_vm_object(contig.clone()),
                0,
                ARCH_MMU_FLAG_PERM_READ | ARCH_MMU_FLAG_PERM_USER,
            ));

        {
            let mut scope = MaybeUninit::<DeferredDeleteScope>::uninit();
            // SAFETY: `scope` is fresh stack storage that is not active on any thread, and
            // `_guard` is dropped normally at block exit (not leaked) on the same thread in
            // blockable thread context with interrupts enabled and no locks held.
            let _guard = unsafe { DeferredDeleteGuard::enter(&mut scope) };

            // A non-waiting `soft_fault` must not drain an enclosing scope (so usercopy faults do
            // not prematurely drain the enclosing syscall root scope under inner frames/locks).
            let clone_nowait = unwrap_ok!(root_paged.create_clone(
                Resizability::NonResizable,
                SnapshotType::Full,
                0,
                PAGE_SIZE,
                false,
            ));
            expect_eq!(root_paged.vmo().num_children(), 1);
            drop(clone_nowait);
            expect_eq!(root_paged.vmo().num_children(), 1);

            // SAFETY: `user` is an unused test user aspace, and this kernel unittest runs on an
            // initialized `Thread` in blockable thread context (`!blocking_disallowed()`) with
            // interrupts enabled, no locks or `ChainLockTransaction` held, and `_guard`'s
            // `DeferredDeleteScope` unaliased.
            expect_ok!(unsafe { user.soft_fault(mapping.base, pf_flag::USER) });
            expect_eq!(root_paged.vmo().num_children(), 1);
            expect_true!(has_active_scope());

            // Faulting a decommitted loaned page in `contig_mapping` hits `Status::SHOULD_WAIT`
            // and waits on `MultiPageRequest::wait`, which drains the queued VMO while leaving
            // `scope` installed.
            // SAFETY: Same preconditions as `soft_fault` above.
            expect_ok!(unsafe { user.soft_fault(contig_mapping.base, pf_flag::USER) });
            expect_eq!(root_paged.vmo().num_children(), 0);
            expect_true!(has_active_scope());
        }

        expect_false!(has_active_scope());
        drop(contig_mapping);
        drop(mapping);
        drop(user);
        drop(contig);
        drop(root_paged);
    }

    /// Test [`PageProvider`] that checks whether a `DeferredDeleteScope` is active during
    /// `wait_on_event` and drops a staged channel owning an event handle to verify deferral.
    #[ref_counted]
    #[derive(Recyclable)]
    #[repr(C)]
    struct ScopeCheckPageProvider {
        /// Recorded value of `has_active_scope()` inside `wait_on_event`.
        scope_active_in_wait: AtomicBool,
        /// Recorded `event.current_handle_count()` immediately after dropping the staged channel.
        handles_in_wait: AtomicU32,
        /// Single-threaded slot holding the channel and event staged for the next fault.
        drop_slot: UnsafeCell<Option<(KernelHandle<ChannelDispatcher>, RefPtr<EventDispatcher>)>>,
    }

    // SAFETY: `ScopeCheckPageProvider` is created and accessed synchronously on the single
    // `deferred_deleter` test thread (no other thread ever accesses `drop_slot`).
    unsafe impl Sync for ScopeCheckPageProvider {}

    impl PageProvider for ScopeCheckPageProvider {
        fn properties(&self) -> PageSourceProperties {
            PageSourceProperties {
                is_user_pager: true,
                supports_request_type: [true, false, false],
            }
        }

        unsafe fn send_async_request(&self, _request: &ProviderRequest) {}
        unsafe fn clear_async_request(&self, _request: &ProviderRequest) {}
        unsafe fn swap_async_request(&self, _old: &ProviderRequest, _new_req: &ProviderRequest) {}
        unsafe fn debug_is_page_ok(&self, _page: VmPagePtr, _offset: u64) -> bool {
            true
        }
        unsafe fn on_detach(&self) {}
        unsafe fn on_close(&self) {}

        fn wait_on_event(&self, _event: &Event, _suspendable: bool) -> Result<(), Status> {
            self.scope_active_in_wait.store(has_active_scope(), Ordering::Relaxed);
            // SAFETY: Only the single test thread accesses `drop_slot` (synchronously inside
            // `page_fault_handler` while no other borrow is live).
            let slot = unsafe { (*self.drop_slot.get()).take() };
            let Some((channel, event)) = slot else {
                return Err(Status::BAD_STATE);
            };
            drop(channel);
            self.handles_in_wait.store(event.current_handle_count(), Ordering::Relaxed);
            Err(Status::CANCELED)
        }

        fn dump(&self, _depth: u32, _max_items: u32) {}
    }

    /// Verifies `page_fault_handler` installs a `DeferredDeleteScope` and drains or nests it.
    #[test]
    fn page_fault_handler_installs_scope() {
        assert_false!(has_active_scope());

        let provider = unwrap_ok!(
            fbl::make_ref_counted!(ScopeCheckPageProvider {
                scope_active_in_wait: AtomicBool::new(false),
                handles_in_wait: AtomicU32::new(u32::MAX),
                drop_slot: UnsafeCell::new(None),
            })
            .map_err(|_: AllocError| Status::NO_MEMORY)
        );
        let src = unwrap_ok!(PageSource::create(provider.clone()));
        let vmo = unwrap_ok!(VmObjectPaged::create_external(src, 0, page::SIZE as u64));
        let mapping =
            unwrap_some!(UserMemory::create_from_vmo(VmObjectPaged::into_vm_object(vmo), 0, 0,));

        for with_outer_scope in [false, true] {
            let (channel, event) = unwrap_ok!(channel_owning_event_handle());
            expect_eq!(event.current_handle_count(), 1);
            provider.scope_active_in_wait.store(false, Ordering::Relaxed);
            provider.handles_in_wait.store(u32::MAX, Ordering::Relaxed);
            // SAFETY: Only this test thread accesses `drop_slot`, and `page_fault_handler` is not
            // running yet.
            unsafe {
                *provider.drop_slot.get() = Some((channel, event.clone()));
            }

            {
                let mut outer_scope = MaybeUninit::<DeferredDeleteScope>::uninit();
                let _outer_guard = with_outer_scope.then(|| {
                    // SAFETY: `outer_scope` is fresh stack storage not active on any thread, and
                    // `_outer_guard` drops normally at block exit on this thread in blockable
                    // thread context with interrupts enabled and no locks held.
                    unsafe { DeferredDeleteGuard::enter(&mut outer_scope) }
                });

                // SAFETY: The unittest thread is a live running thread with an attached user
                // `VmAspace`, interrupts are enabled, blocking is permitted, no locks are held,
                // and any installed `DeferredDeleteScope` (`_outer_guard`) has no aliasing Rust
                // references.
                let status = unsafe {
                    crate::vm::page_fault_handler(
                        mapping.base(),
                        fault::flag::USER | fault::flag::NOT_PRESENT,
                    )
                };
                expect_err!(status, Status::CANCELED);
                expect_true!(provider.scope_active_in_wait.load(Ordering::Relaxed));
                expect_eq!(provider.handles_in_wait.load(Ordering::Relaxed), 1);

                if with_outer_scope {
                    expect_true!(has_active_scope());
                    expect_eq!(event.current_handle_count(), 1);
                } else {
                    expect_false!(has_active_scope());
                    expect_eq!(event.current_handle_count(), 0);
                }
            }

            expect_false!(has_active_scope());
            expect_eq!(event.current_handle_count(), 0);
        }
    }

    /// Verifies drain timeslice extension deferral, balance, and nesting.
    #[test]
    fn drain_timeslice_extension_and_nesting() {
        use crate::kernel::thread::{AutoExpiringPreemptDisabler, preempt_is_enabled};
        use crate::platform_rs::timer::DurationMono;

        assert_false!(has_active_scope());
        assert_true!(preempt_is_enabled());

        let destroyed = AtomicUsize::new(0);
        // Only this thread touches `destroyed`, so `Relaxed` suffices.
        let destroyed_count = || destroyed.load(Ordering::Relaxed);

        // Verify deterministically (via `DurationMono::INFINITE` to avoid racing a 150 us expiry
        // under emulation or sanitizers) that destructors run with preemption deferred solely by a
        // timeslice extension across intervening `TheHeapLock` frees and `Dispatcher` teardown,
        // and that preemption is restored once draining finishes.
        {
            let mut order = OrderLog::new();
            let order_ptr = NonNull::from_mut(&mut order);
            let (channel, event) = unwrap_ok!(channel_owning_event_handle());
            {
                let mut scope = MaybeUninit::<DeferredDeleteScope>::uninit();
                // SAFETY: `scope` is fresh stack storage not active on any thread, and `_guard` is
                // dropped normally at block exit in blockable thread context with interrupts
                // enabled and no locks held.
                let _guard = unsafe { DeferredDeleteGuard::enter(&mut scope) };

                let child = ChainNode::new_ref(2, &destroyed, Some(order_ptr), None);
                let parent = ChainNode::new_ref(1, &destroyed, Some(order_ptr), Some(child));
                drop(parent);
                drop(channel);
                expect_eq!(destroyed_count(), 0);
                expect_eq!(event.current_handle_count(), 1);

                // SAFETY: Running on an initialized `Thread` in blockable thread context with
                // interrupts enabled, no conflicting locks held, and no aliasing Rust references to
                // the active `DeferredDeleteScope`.
                unsafe { drain_current_with_extension(DurationMono::INFINITE) };
                expect_true!(preempt_is_enabled());
            }
            expect_eq!(destroyed_count(), 2);
            expect_eq!(event.current_handle_count(), 0);
            expect_eq!(order.len, 2);
            expect_eq!(order.ids[0], 1);
            expect_eq!(order.ids[1], 2);
            expect_true!(order.has_timeslice_extension[0]);
            expect_true!(order.has_timeslice_extension[1]);
            expect_true!(preempt_is_enabled());
        }

        // Draining through the default 150 us extension path (`DeferredDeleteGuard` exit) without
        // an outer extension must restore preemption cleanly. Do not assert mid-drain deferral
        // under 150 us, as the extension could expire under emulation or sanitizers.
        {
            let (channel, event) = unwrap_ok!(channel_owning_event_handle());
            {
                let mut scope = MaybeUninit::<DeferredDeleteScope>::uninit();
                // SAFETY: As above; `_guard` is dropped normally at block exit in blockable
                // thread context with interrupts enabled and no locks held.
                let _guard = unsafe { DeferredDeleteGuard::enter(&mut scope) };

                let child = ChainNode::new_ref(4, &destroyed, None, None);
                let parent = ChainNode::new_ref(3, &destroyed, None, Some(child));
                drop(parent);
                drop(channel);
                expect_eq!(destroyed_count(), 2);
                expect_eq!(event.current_handle_count(), 1);
            }
            expect_eq!(destroyed_count(), 4);
            expect_eq!(event.current_handle_count(), 0);
            expect_true!(preempt_is_enabled());
        }

        // Inside an outer timeslice extension, draining must preserve the caller's extension.
        {
            let _outer_ext = AutoExpiringPreemptDisabler::new(DurationMono::INFINITE);
            expect_true!(has_timeslice_extension_only());

            let mut order = OrderLog::new();
            let order_ptr = NonNull::from_mut(&mut order);
            let (channel, event) = unwrap_ok!(channel_owning_event_handle());
            {
                let mut scope = MaybeUninit::<DeferredDeleteScope>::uninit();
                // SAFETY: As above; `_guard` is dropped normally at block exit in blockable
                // thread context with interrupts enabled and no locks held.
                let _guard = unsafe { DeferredDeleteGuard::enter(&mut scope) };

                let child = ChainNode::new_ref(6, &destroyed, Some(order_ptr), None);
                let parent = ChainNode::new_ref(5, &destroyed, Some(order_ptr), Some(child));
                drop(parent);
                drop(channel);
            }

            expect_eq!(destroyed_count(), 6);
            expect_eq!(event.current_handle_count(), 0);
            expect_eq!(order.len, 2);
            expect_eq!(order.ids[0], 5);
            expect_eq!(order.ids[1], 6);
            expect_true!(order.has_timeslice_extension[0]);
            expect_true!(order.has_timeslice_extension[1]);
            expect_true!(has_timeslice_extension_only());
        }
        expect_true!(preempt_is_enabled());
        expect_false!(has_active_scope());
    }
}
