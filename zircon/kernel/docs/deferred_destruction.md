# Deferred Object Destruction

## Overview

Zircon kernel threads execute on small stacks (typically 8 KiB).
Reference-counted kernel objects (`Dispatcher` and `VmObject` subclasses) can
form deep ownership graphs, such as nested `ChannelDispatcher` messages carrying
channel handles, `JobDispatcher` trees, or long `VmObject` copy-on-write clone
chains. Their destructors can also require non-trivial stack space to acquire
`CriticalMutex` locks, tear down mappings, and return pages to the PMM.

Destroying such graphs recursively at the point where a reference count drops to
zero risks overflowing the kernel stack, and runs destructors deep inside call
stacks where locks may still be held. `Dispatcher` used to bound the recursion
with a per-thread list that was drained at the first `fbl_recycle()` call, which
still ran destructors wherever that call happened to be. `VmObject` defers
deletion through a separate lock-guarded global `VmDeferredDeleter` list.

Unified deferred destruction (`zircon/kernel/kernel/deferred_deleter.rs` and
`zircon/kernel/include/kernel/deferred_deleter.h`) is a single lock-free,
per-thread FIFO scope installed at kernel entry points and drained iteratively
as the stack unwinds. `Dispatcher` uses it. `VmObject` does not yet; the last
section of this document records how it is expected to join.

## Data Structures

### `DeferredDeleteNode`

`DeferredDeleteNode` is defined in Rust as an 8-byte, 8-byte-aligned
singly-linked node embedded in each participating reference-counted base class
(`Dispatcher`), with an `OpaqueStorage`-backed C++ wrapper in
`zircon/kernel/include/kernel/deferred_deleter.h` representing its inline
allocation in C++ classes. It contains a single `next` word:

* `UNQUEUED` (`usize::MAX`, low bits `0b111`) when the object is not queued.
* `null` (`0`) when the object is the tail of a `DeferredDeleteScope`.
* A tagged pointer to the next queued object otherwise.

In `Dispatcher` the node occupies the word that the list node of the previous
per-thread deleter used, so `sizeof(Dispatcher)` is unchanged. Debug assertions
verify that nodes are never double-enqueued or destroyed while still linked.

### Pointer Tagging (`DeferredDeleteKind`)

Because participating heap objects are at least 8-byte aligned, the low two bits
of each queued object pointer encode `DeferredDeleteKind` (`Dispatcher = 0`,
and `TestObject = 2` in kernel unit tests; the value `1` is unassigned and
reserved for `VmObject`). Low-bit tagging allows heterogeneous objects to share
one queue and dispatch node lookup and destruction without storing a vtable or
function pointer in `DeferredDeleteNode`. Because bit 2 is always `0` on valid
tagged pointers, `UNQUEUED` (`usize::MAX`) cannot collide with any valid queue
entry.

### `DeferredDeleteScope` and Thread-Local Discovery

`DeferredDeleteScope` is defined in Rust as a 16-byte stack-allocated queue
header (installed via `MaybeUninit<DeferredDeleteScope>` paired with
`DeferredDeleteGuard` or `enter_raw` / `leave_raw` in Rust, and via the
`OpaqueStorage`-backed `DeferredDeleteScope` wrapper in C++):

* `head`: pointer to the first tagged object entry, or `null` when empty.
* `tail`: pointer to `head` when empty, or to the tail node's `next` field when
  non-empty, enabling O(1) FIFO tail append. When a scope is nested inside an
  already-active outer scope (or detached), `tail` is `null`.

The syscall path is the one entry point that does not use stack storage. Its
root scope is embedded in `Thread` (`syscall_deferred_delete_scope`) and is
installed by `enter_syscall_root` and left by `try_leave_empty_syscall_root` /
`drain_and_leave_syscall_root`. A thread cannot nest syscalls, so one scope per
thread suffices, and a stack-allocated scope would put an address-escaping local
in the `#[inline(always)]` `do_syscall` body that is stamped into every
`wrapper_*` function, costing each of them a SafeStack unsafe-stack frame on
x86-64 and the tail call into `do_syscall_post`. Because the syscall scope is
never nested and is never detached before the syscall returns, its enter and
leave skip the nesting checks that `enter_raw` / `leave_raw` perform. For the
same reason the root scope is the one exception to a detached scope having a
`null` `tail`: when `try_leave_empty_syscall_root` detaches the empty root scope
it only clears `Thread::recursive_object_deletion_list` and leaves `tail`
pointing at `head`. Nothing reads the root scope while it is detached, and the
next `enter_syscall_root` rewrites both fields.

The outermost active scope on a thread is registered in
`Thread::recursive_object_deletion_list`, providing O(1) thread-local lookup
with no locks, atomic operations, or cross-CPU contention. While active and
during `Drop`, scope storage is manipulated strictly through raw pointers and
`UnsafeCell` without holding live `&` or `&mut` Rust references
(`DeferredDeleteGuard<'a>` binds the storage lifetime via
`PhantomData<&'a mut MaybeUninit<DeferredDeleteScope>>`), ensuring that
transitive destructors can soundly append to the scope via the thread-local
pointer under Stacked Borrows and Tree Borrows.

## Lifecycle

### 1. Scope Installation and Nesting

Entry-point scopes are installed where threads enter the kernel or process
asynchronous work items:

* Syscalls (`do_syscall_pre` / `do_syscall_post` in
  `zircon/kernel/lib/syscalls/syscalls.rs`), using the root scope embedded in
  `Thread`. `do_syscall_post` only tests whether the scope is empty; draining a
  non-empty scope is delegated to the out-of-line `do_syscall_post_drain`.
* User exceptions (`dispatch_user_exception` in
  `zircon/kernel/object/exception.rs`).
* DPC worker callbacks (`DpcQueue::do_work` in `zircon/kernel/kernel/dpc.rs`).
* Pending thread-signal handlers (`process_pending_signals` /
  `process_pending_signals_slow` in `zircon/kernel/kernel/thread/signals.rs` around
  `ProcessDispatcher::kill`, `current_do_suspend`, and
  `current_do_sample_stack`).
* User thread startup (`ThreadDispatcher::StartRoutine` in
  `zircon/kernel/object/thread_dispatcher.cc`, around the job-debugger and
  `ZX_EXCP_THREAD_STARTING` notifications).
* Thread exit (`thread::current_exit` in `zircon/kernel/kernel/thread/lifecycle.rs`,
  around `ThreadDispatcher::exiting_current`).

If an outer `DeferredDeleteScope` is already installed on the current thread
(for example, when `thread::current_exit` is reached from `zx_thread_exit` under
the syscall root scope), nested scopes leave `tail` set to `null` and act as
no-ops on entry and exit. Deferred objects therefore remain queued until
execution unwinds to the outermost entry point, after inner locks have been
released.

### 2. Enqueue at Reference Count Zero

When the last reference to a `Dispatcher` is dropped from either C++
(`fbl::RefPtr<T>`, `KernelHandle<T>`) or Rust (`fbl::RefPtr<T>`),
`Dispatcher::fbl_recycle()` invokes `DeferredDeleter::EnqueueDispatcher`. All
C++ `Dispatcher` subclasses (verified at compile time by
`DISPATCHER_VERIFY_OFFSET`) inherit `fbl::Recyclable<Derived>` and forward
`fbl_recycle()` to the base class so typed `RefPtr<Derived>` drops always route
through deferred recycling.

Because only the `1 -> 0` reference-count transition enqueues an object, the
caller holds unique ownership of the object and its `DeferredDeleteNode`.
Appending to the current thread's scope tail is O(1), allocation-free, and
lock-free.

### 3. Missing-Scope Synchronous Fallback

Code running outside an entry-point scope (such as early boot initialization
after `thread::init_early`, standalone kernel threads, or `k ut` unit tests
that check destructor side effects immediately after dropping a `RefPtr`) may
drop reference-counted objects when `Thread::recursive_object_deletion_list` is
`null`.

In that case, `enqueue_without_scope` installs a temporary `DeferredDeleteScope`
on the current stack frame, enqueues the object, and drains the scope
immediately before returning. Callers outside entry points thus retain
synchronous destruction semantics while still tearing down arbitrarily deep
object graphs iteratively in O(1) stack space.

### 4. Iterative Drain and Loop Detection

When the outermost scope unwinds, `leave_raw` detaches immediately if `head` is
`null`. When `head` is non-null, the cold `drain_installed` path pops entries
from `head` one by one while keeping the scope registered on `Thread`:

1. Unlink the head node and reset its `next` field to `UNQUEUED` (updating
   `tail` back to `&head` if the queue becomes empty).
2. Destroy the object according to the pointer's `DeferredDeleteKind` tag. A
   `Dispatcher` is destroyed by `Dispatcher::destroy_deferred`, which runs a
   C++ `delete` through the `Dispatcher` base pointer and its virtual
   destructor.
3. Any child or peer references dropped by that destructor append to `tail` and
   are processed by subsequent iterations of the same flat loop.

`drain_installed` counts destroyed objects in a single drain pass and asserts
`destroyed_count <= MAX_DEFERRED_DELETIONS` (`16 * 1024 * 1024`) in debug builds
to catch unbounded re-queuing bugs while permitting legitimate teardown of large
handle tables.

### 5. Non-Unwinding Stack Transitions

Paths that abandon or reset the current kernel stack without unwinding enclosing
frames must leave no scope installed and no object queued. Where the path owns
the scope, a lexical block bounds it, so the scope drains and detaches (with
interrupts enabled) at the closing brace, before the non-returning call:

* `ThreadDispatcher::StartRoutine` (`zircon/kernel/object/thread_dispatcher.cc`)
  closes the block around its debugger notifications before it disables
  interrupts and enters user mode.
* `process_pending_signals_slow` (`zircon/kernel/kernel/thread/signals.rs`) closes the
  block around each handler before it disables interrupts again. It can leave
  restricted mode (`restricted_leave_iframe` / `restricted_leave_syscall`)
  without unwinding, so it, those functions, and the restricted-mode syscall
  vector (`syscall_from_restricted`) require that no scope is active on entry.

Where the scope belongs to an enclosing frame that will never be unwound, the
path drains and detaches it explicitly:

* `thread::current_exit` (`zircon/kernel/kernel/thread/lifecycle.rs`) calls
  `drain_and_detach_current()` before disabling interrupts and terminating, to
  cover a caller's scope (the syscall root scope under `zx_thread_exit`, or
  the scope of `dispatch_user_exception`). On empty kernel-only bootstrap exit
  paths such as `secondary_cpu_entry`, `drain_and_detach_current()` is a no-op
  even with interrupts disabled.
* `restricted_enter` calls `drain_current_on()` before disabling interrupts; if
  a thread signal is pending, it re-enables interrupts and returns normally
  through `do_syscall` with the syscall's scope still attached. Otherwise, once
  committed to entering restricted mode, it calls `detach_empty_on()` before
  resetting the kernel stack.

### 6. Unbounded Waits

A scope must not hold queued objects across a blocking wait that has no time
limit: their destructors, and the side effects other threads observe from them
(`PEER_CLOSED`, `on_zero_handles`, a process being killed), would be delayed for
as long as the wait lasts. Paths that block indefinitely under an entry-point
scope therefore call `drain_current()` at a point where no locks are held,
before blocking:

* `ExceptionHandlerIterator::next` (`zircon/kernel/object/exception.rs`) before
  offering an exception to each handler, and
  `ThreadDispatcher::handle_single_shot_exception` before sending
  `ZX_EXCP_THREAD_STARTING`, `ZX_EXCP_THREAD_EXITING`, and job-debugger
  notifications. A handler channel found peer-closed by
  `Exceptionate::send_exception` is thus destroyed before the next handler is
  waited on.
* `current_do_suspend` (`zircon/kernel/kernel/thread/signals.rs`) after
  `ThreadDispatcher::suspending()` and before the thread is descheduled.
* `PageRequest::wait` (`zircon/kernel/vm/page_source.rs`) before waiting for a
  page provider, which for a user pager may take arbitrarily long or never
  respond. Every user copy (`copy_to_user` / `copy_from_user`, and the handle
  and result writeback at the end of a syscall) that faults on a pager-backed
  VMO waits here, so a syscall that drops a `Dispatcher` and then touches user
  memory needs no drain of its own. A destructor run by this drain may close
  the very page source being waited on; the wait then fails instead of
  blocking.

Syscalls whose purpose is to wait (`zx_object_wait_one`, `zx_port_wait`,
`zx_futex_wait`, `zx_nanosleep`, and similar) do not drain before they block.
An object whose last reference such a syscall releases before blocking stays
queued until the syscall returns.

## Execution Context and Locking Invariants

* **Thread context required**: Enqueuing, scope installation/exit, and draining
  all require an initialized `Thread` in blockable thread context
  (`!blocking_disallowed()`). Interrupt handlers and other non-blockable
  contexts (`mp_sync_exec`, `SeqLock` write guards, VCPU execution) must never
  drop the final reference to a deferred-delete object or manipulate a scope.
  Enqueuing asserts this in all build configurations: entry points keep a scope
  installed for their whole duration, so an enqueue from interrupt context would
  otherwise corrupt the interrupted thread's queue.
* **Enqueue locking**: When a `DeferredDeleteScope` is already installed on the
  current thread, enqueuing only touches thread-local pointers and is safe while
  holding spinlocks, `ChainLock`s, or mutexes, or while interrupts are disabled.
* **Drain locking**: Draining queued objects (including the missing-scope
  synchronous fallback, `drain_current()`, and non-empty
  `drain_and_detach_current()`) requires no
  spinlocks or active `ChainLockTransaction`, no locks held that could conflict
  with the destructors of queued objects, and interrupts enabled once the
  scheduler is active on the current CPU (`!ints_disabled() ||
  !scheduler::peek_is_active(curr_cpu_num())`, permitting pre-scheduler early
  boot initialization hooks). In `do_syscall_post`, draining runs before
  `disable_ints()`.

## Planned `VmObject` Migration

`VmObject` is not on this queue: it still defers deletion through
`VmDeferredDeleter` (`zircon/kernel/vm/vm_object.rs`). It is expected to embed a
`DeferredDeleteNode` and be queued under the tag value `1`. Two constraints
shape that change:

* C++ `VmObjectPaged` inherits privately from `VmObject`, so a typed
  `RefPtr<VmObjectPaged>` does not see `fbl::Recyclable<VmObject>`. The concrete
  paged and physical types will each need a recycle hook that enqueues the
  object instead of destroying it directly.
* The drain loop will have to destroy a queued `VmObject` through a deletion
  helper that does not enqueue (choosing the concrete type with `is_paged()`),
  rather than by re-entering `VmObject::fbl_recycle()`.
