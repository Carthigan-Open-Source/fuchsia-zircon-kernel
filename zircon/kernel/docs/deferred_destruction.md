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
still ran destructors wherever that call happened to be. `VmObject` used to
defer deletion through a separate lock-guarded global deferred-deleter list.

Unified deferred destruction (`zircon/kernel/kernel/deferred_deleter.rs` and
`zircon/kernel/include/kernel/deferred_deleter.h`) is a single lock-free,
per-thread FIFO scope installed at kernel entry points and drained iteratively
as the stack unwinds. Both `Dispatcher` and `VmObject` use it.

## Data Structures

### `DeferredDeleteNode`

`DeferredDeleteNode` is defined in Rust as an 8-byte, 8-byte-aligned
singly-linked node embedded in each participating reference-counted base class
(`Dispatcher` and `VmObject`), with an `OpaqueStorage`-backed C++ wrapper in
`zircon/kernel/include/kernel/deferred_deleter.h` representing its inline
allocation in C++ classes. It contains a single `next` word:

* `UNQUEUED` (`usize::MAX`, low bits `0b111`) when the object is initialized and,
  in debug builds, after it is unlinked from a scope.
* `null` (`0`) when the object is the tail of a `DeferredDeleteScope`.
* A tagged pointer to the next queued object otherwise.

In the 40-byte Rust `Dispatcher` (embedded in C++ concrete dispatchers via
`DispatcherStorage`) the node occupies the word that the list node of the
previous per-thread deleter used without adding size overhead, and in `VmObject`
it replaces the embedded word of the previous deferred deleter, so
`sizeof(VmObject)` is unchanged. Debug assertions verify that nodes are never
double-enqueued or destroyed while still linked; in release builds
`DeferredDeleteNode::take_next` only reads `next` and skips the dead `UNQUEUED`
write right before destroying the object.

### Pointer Tagging (`DeferredDeleteKind`)

Because participating heap objects are at least 8-byte aligned, the low two bits
of each queued object pointer encode `DeferredDeleteKind` (`Dispatcher = 0`,
`VmObject = 1`, and `TestObject = 2` in kernel unit tests). Low-bit tagging
allows heterogeneous objects to share one queue and dispatch node lookup and
destruction without storing a vtable or function pointer in
`DeferredDeleteNode`. Because bit 2 is always `0` on valid tagged pointers,
`UNQUEUED` (`usize::MAX`) cannot collide with any valid queue entry.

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
`null` `tail`: when `try_leave_empty_syscall_root` or
`drain_and_leave_syscall_root` detaches the root scope it only clears
`Thread::recursive_object_deletion_list` and leaves `tail` pointing at `head`.
Nothing reads the root scope while it is detached, and the next
`enter_syscall_root` rewrites both fields.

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
  non-empty scope, detaching the root scope, and finishing the syscall are
  flattened into the out-of-line `do_syscall_post_drain` tail callee, which
  receives the already-loaded `Thread` pointer and first queued entry from
  `try_leave_empty_syscall_root`.
* Hardware page faults (`vmm::page_fault_handler` in `zircon/kernel/vm/vmm.rs`,
  for non-access user-address faults).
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
* x86 hypervisor guest entry (`VmxVcpu::enter` in
  `zircon/kernel/arch/x86/hypervisor/vmx/vcpu.rs` and `SvmVcpu::enter` in
  `zircon/kernel/arch/x86/hypervisor/svm/vcpu.rs`), ensuring a scope is active
  across the loop (nested no-op under `zx_vcpu_enter`) so drops while
  `AutoVmcs` or `AutoVmcb` keeps interrupts disabled always enqueue rather than
  invoking the synchronous fallback.
* Normal kernel console commands (`command_loop` in
  `zircon/kernel/lib/console/mod.rs`, outside `COMMAND_LOCK` so destructors run
  after the command finishes and releases the console lock; the panic shell
  does not install a scope).
* Standalone kernel diagnostics/boot paths that walk the job tree
  (`mwd_thread` in `zircon/kernel/object/diagnostics.rs` and `ktrace_init_hook`
  in `zircon/kernel/lib/ktrace/src/mod.rs`).

If an outer `DeferredDeleteScope` is already installed on the current thread
(for example, when `thread::current_exit` is reached from `zx_thread_exit` under
the syscall root scope), nested scopes leave `tail` set to `null` and act as
no-ops on entry and exit. Deferred objects therefore remain queued until
execution unwinds to the outermost entry point, after inner locks have been
released.

### 2. Enqueue at Reference Count Zero

When the last reference to a `Dispatcher` or `VmObject` is dropped from either
C++ (`fbl::RefPtr<T>`, `KernelHandle<T>`) or Rust (`fbl::RefPtr<T>`),
`<Dispatcher as Recyclable>::recycle` (invoked directly from Rust or via
`rust_dispatcher_recycle` from C++) calls `deferred_deleter::enqueue_dispatcher`
and `VmObject::fbl_recycle()` forwards via `rust_vm_object_recycle` to
`<VmObject as Recyclable>::recycle` (`deferred_deleter::enqueue_vm_object`). All
concrete C++ dispatcher classes declare `fbl::Recyclable<Class>` via
`DECLARE_DISPATCHER(Class)` (with `MemoryStallEventDispatcher` forwarding to
`EventDispatcher::fbl_recycle()`) so typed `RefPtr<Class>` drops always route
through deferred recycling. For `VmObject`, both Rust `VmObjectPaged` and Rust
`VmObjectPhysical` embed `VmObject` at offset 0 and share its single reference
count; the C++ `VmObject` facade deletes its constructor and destructor, and
both concrete types' Rust `Recyclable` implementations forward to
`<VmObject as Recyclable>::recycle` so typed derived drops enqueue through a
single cold entry point rather than destroying directly.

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
`null`. When `head` is non-null, the shared drain loop (`drain_scope_from_first`,
inlined into `do_syscall_post_drain`, `drain_and_detach_installed`, and
`drain_installed`) pops entries starting from the already-loaded first entry
while keeping the scope registered on `Thread`:

1. Unlink the head node, resetting its `next` field to `UNQUEUED` in debug
   builds (and updating `tail` back to `&head` if the queue becomes empty).
2. Destroy the object according to the pointer's `DeferredDeleteKind` tag. A
   `Dispatcher` is destroyed by `Dispatcher::destroy_deferred`, which dispatches
   concrete C++ `delete` by `DispatcherKind`. A `VmObject` is destroyed by
   `VmObject::destroy_deferred`, which dispatches by `is_paged()` to
   `VmObjectPaged::destroy_deferred` or `VmObjectPhysical::destroy_deferred`
   without re-entering `fbl_recycle()`.
3. Any child or peer references dropped by that destructor append to `tail` and
   are processed by subsequent iterations of the same flat loop.

`drain_scope_from_first` holds a timeslice-extension guard (equivalent to
`AutoExpiringPreemptDisabler` with `DEFAULT_TIMESLICE_EXTENSION`, 150 us,
projecting `PreemptionState` directly from the caller's `current` `Thread`
pointer to avoid an extra per-CPU thread load) across the drain loop so
`CriticalMutex` acquisitions performed by destructors (such as `TheHeapLock` in
`sized_free`) share a single timeslice extension rather than repeating
`PreemptionState` relaxed load/store setup and pending-preemption teardown per
acquisition, while preserving any outer caller-installed extension and bounding
deferral to one default extension budget. This saves instructions once a drain
performs at least two `CriticalMutex` acquisitions at the cost of extra
setup/teardown instructions on single-acquisition drains.

Holding the extension across the drain loop has a preemption trade-off compared
with narrow lock-scoped extensions (such as `HandleTable::clean` or
`handle_dup_replace`): it defers local preemption for up to 150 us across
unguarded destructor work and plain-mutex spins, and contended `CriticalMutex`
acquisitions inside destructors observe the outer extension and skip rollback
in `Mutex::acquire_contended_mutex`. If local preemption becomes pending while
spinning on a contended `CriticalMutex`, toggling `preempt_disabler` enters
`preempt_reenable_slow` without yielding until the extension expires or the
spin otherwise terminates. This cannot deadlock because spinning remains
bounded and blocking still proceeds normally.

`drain_scope_from_first` counts destroyed objects in a single drain pass and
asserts `destroyed_count <= MAX_DEFERRED_DELETIONS` (`16 * 1024 * 1024`) in
debug builds to catch unbounded re-queuing bugs while permitting legitimate
teardown of large handle tables.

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
* `restricted_enter` (`zircon/kernel/kernel/restricted.rs`) calls
  `drain_current_on()` before disabling interrupts; if a thread signal is
  pending, it re-enables interrupts and returns normally through `do_syscall`
  with the syscall's scope still attached. Otherwise, once committed to
  entering restricted mode, it calls `detach_empty_on()` before resetting the
  kernel stack.

### 6. Unbounded Waits

A scope must not hold queued objects across a blocking wait that has no time
limit: their destructors, and the side effects other threads observe from them
(`PEER_CLOSED`, `on_zero_handles`, a process being killed), would be delayed for
as long as the wait lasts. Paths that block indefinitely under an entry-point
scope therefore call `drain_current()` at a point where no locks are held,
before blocking:

* `ExceptionHandlerIterator::next` and
  `dispatch_to_all_job_debugger_channels_until_handled`
  (`zircon/kernel/object/exception.rs`) before offering an exception to each
  handler, and `ThreadDispatcher::handle_single_shot_exception`
  (`zircon/kernel/object/thread_dispatcher.rs`) before sending
  `ZX_EXCP_THREAD_STARTING`, `ZX_EXCP_THREAD_EXITING`, and job-debugger
  notifications. A handler channel found peer-closed by
  `Exceptionate::send_exception` is thus destroyed before the next handler is
  waited on.
* `current_do_suspend` (`zircon/kernel/kernel/thread/signals.rs`) after
  `ThreadDispatcher::suspending()` and before the thread is descheduled.
* `PageRequest::wait` (`zircon/kernel/vm/page_source.rs`) before waiting for a
  page provider, which for a user pager may take arbitrarily long or never
  respond, and `AnonymousPageRequest::allocate`
  (`zircon/kernel/vm/anonymous_page_request.rs`) before blocking on PMM page
  reclamation (which may stall up to 30 seconds before panicking, and queued
  `VmObject`s may themselves hold reclaimable pages). Every user copy
  (`copy_to_user` / `copy_from_user`, and the handle and result writeback at
  the end of a syscall) and every VM operation (`VmAspace::page_fault_internal`,
  `VmAddressRegion::range_op`, `VmAddressRegion::commit_high_memory_priority`,
  `sys_process_write_memory`) that blocks on a `MultiPageRequest` waits through
  one of these two primitives, so dropping a `Dispatcher` or `VmObject` before
  the wait does not delay its destructor's side effects (`PEER_CLOSED`,
  `on_zero_handles`, `ZX_VMO_ZERO_CHILDREN`, page reclamation). In
  `VmAspace::page_fault_internal`, local `(object, mapping)` references are
  dropped before `MultiPageRequest::wait` so a VMO concurrently unmapped during
  the current `Status::SHOULD_WAIT` iteration is also destroyed before waiting.
  A destructor run by `PageRequest::wait` may close the very page source being
  waited on; the wait then fails instead of blocking.
* `FutexContext::futex_wait` (`zircon/kernel/object/futex_context.rs`) after a
  `soft_fault` retry on the user futex pointer (once all futex locks are
  released and interrupts are re-enabled), so any VMO dropped during fault
  resolution is destroyed before looping back to re-acquire locks and block
  indefinitely on the futex wait queue.
* Blocking syscalls that copy in from user memory before waiting:
  * `sys_object_wait_many` (`zircon/kernel/lib/syscalls/object_wait.rs`) after
    `copy_slice_from_user` and releasing `handle_table.read_lock()`, before
    `event.wait`.
  * `channel_call_noretry` and `channel_call_finish`
    (`zircon/kernel/lib/syscalls/channel.rs`, covering `zx_channel_call*` and
    `zx_channel_call_etc*`) after copying call arguments, message bytes, and
    handles from user memory, before `ChannelDispatcher::call` or
    `ChannelDispatcher::resume_interrupted_call`.
  * `sys_debug_write` and `sys_debug_send_command`
    (`zircon/kernel/lib/syscalls/debug.rs`) after `copy_slice_from_user`, before
    `dlog_serial_write_interruptible` (which blocks while serial output is
    suspended) or `console_run_script`.

  Because `vmm::page_fault_handler`'s `DeferredDeleteGuard` is a nested no-op
  under the syscall root scope and non-waiting faults do not drain, draining
  after the last user copy-in ensures that a `VmObject` whose last reference was
  dropped during fault resolution (for example, when another thread atomically
  replaced the mapping) is not held queued across the wait.
* Hypervisor guest-entry loops at each loop iteration boundary before entering
  the guest indefinitely or running the next VM exit:
  * `VmxVcpu::enter` (`zircon/kernel/arch/x86/hypervisor/vmx/vcpu.rs`), outside
    `AutoVmcs`.
  * `SvmVcpu::enter` (`zircon/kernel/arch/x86/hypervisor/svm/vcpu.rs`), outside
    `AutoVmcb`.
  * `Vcpu::enter` (`zircon/kernel/arch/arm64/hypervisor/vcpu.rs`), outside
    `AutoGich`.

  On x86 VMX and SVM, `AutoVmcs::invalidate` and `AutoVmcb::invalidate` leave
  interrupts disabled until the guard is dropped at the end of the loop
  iteration (and a multi-iteration `GuestPhysicalAspace::page_fault` can
  enqueue a `PortDispatcher` inside `PageRequest::wait` before a subsequent
  wait). `PageRequest::wait` and `AnonymousPageRequest::allocate` therefore
  skip draining when `ints_disabled()` holds; `VmxVcpu::enter` and
  `SvmVcpu::enter` keep a `DeferredDeleteScope` installed across the loop so
  drops inside `vmexit_handler` (such as `pv_clock_*` or `PageRequest::wait`)
  never hit `enqueue_without_scope` with interrupts disabled, and drain the
  scope outside `AutoVmcs` or `AutoVmcb` (with interrupts enabled) at each loop
  boundary and on exit.

Pure wait syscalls that perform no user copy-in before blocking
(`zx_object_wait_one`, `zx_object_wait_many` with `count == 0`, `zx_port_wait`,
`zx_interrupt_wait`, `zx_futex_wait` on its non-faulting path, `zx_nanosleep`,
and similar) do not drain before they block. Any object whose last reference
such a syscall releases on its non-faulting path (for example, a dying owner
`ThreadDispatcher` dropped by `validate_futex_owner` in `zx_futex_wait`) stays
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
