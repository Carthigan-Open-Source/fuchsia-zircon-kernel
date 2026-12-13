# Processing pending thread signals

This document describes `process_pending_signals()`, abbreviated PPS below. PPS
is the function that a thread runs immediately before it enters user mode to
act on its pending thread signals. The document covers the contract between PPS
and its callers, the invariants that PPS maintains, and how PPS handles each
signal.

Read [Kernel thread signaling][kernel-thread-signaling] first. That document
explains what thread signals are, why suspend and kill are requests, and how a
signaled thread unwinds to a safe point. This document starts at the safe point.
Some comments in the code still call PPS
`Thread::Current::ProcessPendingSignals()`, the name of the C++ function that
it replaced.

The audience is kernel developers who change PPS, add a thread signal, or add a
path that enters user mode. The following topics are out of scope:

* How signals are raised, and how a blocked thread is woken to notice them.
* How exceptions reach their handlers. See [Exception handling][exceptions].
* How the scheduler suspends and resumes a thread.

In this document:

* [Summary](#summary)
* [Code map](#code-map)
* [Call sites](#call-sites)
* [Caller contract](#caller-contract)
* [Signals](#signals)
* [Processing loop](#processing-loop)
* [Invariants](#invariants)
* [Signal handlers](#signal-handlers)
* [Register state exposure](#register-state-exposure)
* [Other paths into user mode](#other-paths-into-user-mode)
* [Open questions](#open-questions)
* [Changing this code](#changing-this-code)

## Summary

PPS has the following properties:

* PPS runs on the current thread at the boundary between kernel mode and user
  mode. The caller disables interrupts first and holds no locks.
* PPS loops until it loads the thread's signal word, the `signals` field of
  `Thread`, and finds it zero. PPS enables interrupts only inside that loop, so
  the final load happens with interrupts disabled.
* PPS and its helpers in [`thread/signals.rs`][thread-signals-rs] are the only
  code that acts on signals and clears them, except for `ThreadPtr::resume()`,
  which cancels a pending suspend. `ExceptionDispatcher::wait_for_handle_close()`
  calls `current_suspend_if_pending()` to process `THREAD_SIGNAL_SUSPEND` while
  blocked on an exception handle; other kernel code that reads the signal word
  does so, in most cases, to decide whether to unwind toward PPS.
* PPS can block for an unbounded time. It does not return if the thread exits,
  or if a restricted kick takes the thread out of restricted mode.
* When PPS returns, interrupts are disabled. The caller must enter user mode
  without enabling them.

Together, these properties maintain the central invariant of thread signaling:

> A thread enters user mode only after it observes, with interrupts disabled,
> that no signals are pending. Interrupts stay disabled from that observation
> until the thread is in user mode.

A path that keeps interrupts disabled all the way from kernel entry to user
mode is exempt. See [Other paths into user mode](#other-paths-into-user-mode).

## Code map

PPS, its helpers, and the signal raisers are in
[`thread/signals.rs`][thread-signals-rs]:

* `process_pending_signals(source, gregs)` is the entry point, and it is
  inlined into its callers. It returns if the signal word is zero. Otherwise,
  it calls `process_pending_signals_slow()`.
* `process_pending_signals_slow(source, gregs)` contains the loop and the
  signal handlers. It is never inlined. According to its comment, this keeps
  trap and interrupt entry frames small when no signal is pending, and it
  keeps the function's frame out of exception handlers whose frames stay live
  across nested interrupts.
* `current_do_suspend()`, `current_do_sample_stack()`, and
  `Thread::check_restartable_sequence()` are private helpers. PPS is the only
  caller of the latter two. `current_do_suspend()` is called by PPS and, via
  `current_suspend_if_pending()`, by
  `ExceptionDispatcher::wait_for_handle_close()` in
  [`exception_dispatcher.rs`][exception-dispatcher-rs].

Other thread-signaling definitions are spread across the `thread` module:

* [`thread/mod.rs`][thread-mod-rs] defines the `THREAD_SIGNAL_*` constants
  ([`thread.h`][thread-h] mirrors them for C++ code, and
  [`thread_ffi.cc`][thread-ffi-cc] asserts their values).
* [`thread/lifecycle.rs`][thread-lifecycle-rs] defines `ThreadPtr::resume()`
  and `current_exit()`.
* [`thread/locked.rs`][thread-locked-rs] defines `save_user_state_locked()`
  and `restore_user_state_locked()`.

This document uses PPS for the entry point and the slow path together.

## Call sites

PPS has three kinds of call sites. At each one, the thread is about to enter
user mode:

* Return from a syscall.
* Return from an exception or interrupt that was taken in user mode.
* The first entry into user mode, in `ThreadDispatcher::StartRoutine()` in
  [`thread_dispatcher.cc`][thread-dispatcher-cc]. This call is what stops a
  thread that starts suspended before it runs any user code.

Each architecture has a function named `iframe_process_pending_signals()` that
calls PPS with `GeneralRegsSource::Iframe`. Each architecture exports that
function to assembly and C++ callers as `arch_iframe_process_pending_signals()`.
The architecture-specific call sites are:

* arm64: `.Lpost_syscall` in [`exceptions.S`][arm64-exceptions-s] for
  syscalls, and `arm64_sync_exception()` and `arm64_irq()` in
  [`exceptions.rs`][arm64-exceptions-rs] for exceptions and interrupts.
* riscv64: `riscv64_syscall_handler()` for syscalls, and
  `riscv64_exception_handler()` for exceptions and interrupts. Both are in
  [`exceptions.rs`][riscv64-exceptions-rs]. The syscall handler calls
  `process_pending_signals()` directly.
* x86-64: `x86_syscall_cleanup_and_return` in [`syscall.S`][x86-syscall-s]
  for syscalls, and `exception_handler()` in
  [`exceptions.rs`][x86-exceptions-rs] for exceptions and interrupts. The
  syscall path calls `x86_syscall_process_pending_signals()`, which passes
  `GeneralRegsSource::Syscall`. The exported symbols are defined in
  [`exceptions_ffi.rs`][x86-exceptions-ffi-rs].

The call sites share the following behavior:

* **Syscall exit tests before it calls.** `do_syscall_post()` in
  [`syscalls.rs`][syscalls-rs] disables interrupts and then samples whether the
  signal word is nonzero. On arm64 and x86-64, the syscall exit path calls PPS
  only if the word was nonzero. The exception and interrupt handlers listed
  above call PPS without testing the word, and PPS returns after one load if
  no signal is pending.
* **Syscall exit stores the return value first.** The exit path writes the
  syscall's return value into the register frame before it calls PPS. A
  debugger that reads the registers of a thread suspended at syscall exit sees
  the return value.
* **Interrupt exit finishes the handler and preempts first.** An interrupt
  handler calls `int_handler_finish()` and performs any pending preemption
  before it calls PPS. `int_handler_finish()` ends the part of the handler in
  which preemption and blocking are disabled, and PPS needs both.
  [Invariants](#invariants) explains why preemption comes first.
* **riscv64 calls PPS on every return from a syscall.** Syscalls arrive
  through the common trap handler. The syscall handler calls PPS if the
  syscall reported signals. The common handler then calls PPS, as it does for
  every trap from user mode. After a call from the syscall handler, the common
  handler's call finds no signals unless one was raised in between.

## Caller contract

The `# Safety` section of the comment on `process_pending_signals()` lists the
preconditions that callers must uphold. This section describes the conditions
that shape PPS, and it adds the postconditions.

### Preconditions

The caller must guarantee the following when it calls PPS:

* Interrupts are disabled. PPS checks this with a debug assertion.
* `gregs` points to the register frame: the frame on the kernel stack that
  holds the thread's user-mode general registers. `source` identifies the
  frame type. The type is `GeneralRegsSource::Iframe` for an `Iframe`, or on
  x86-64 `GeneralRegsSource::Syscall` for a `SyscallRegs`. The frame stays
  valid for as long as PPS runs, including when PPS never returns.
* The caller holds no Rust reference to the register frame during the call. A
  debugger can read and write the frame while the thread is stopped.
* The thread is about to enter user mode. It holds no locks, and it is allowed
  to block. PPS relies on this because its handlers block, take mutexes, and
  exit the thread. According to a comment in the stack sampler, the sampler
  also relies on the kernel stack being shallow at this point when it places
  a 512-byte buffer on the stack.
* The thread is not already stopped in an exception. Its
  `suspended_general_regs` pointer is null, and its `user_state_saved` flag is
  false. The `# Safety` section does not state this condition, and debug
  assertions check it only in part. The function that installs the pointer
  asserts that the pointer is null, and the suspend handler asserts that its
  own save of the user state was the first. An exception handler meets the
  condition by letting `dispatch_user_exception()` finish before it calls PPS.
* No `DeferredDeleteScope` is active on the calling thread. PPS installs its
  own scope around handlers that can drop `Dispatcher` objects and leaves it
  before disabling interrupts again, and PPS can exit the thread or leave
  restricted mode without unwinding to an outer scope. (Policy exception
  delivery installs a scope inside `dispatch_user_exception()`.)

### Postconditions

When PPS returns, the following holds:

* Interrupts are disabled.
* PPS loaded the signal word, found it zero, and has not enabled interrupts
  since.
* `suspended_general_regs` is null, and `user_state_saved` is false.
* The register frame might have changed. For example, a debugger can write
  registers while the thread is suspended or in a policy or user exception, the
  restartable sequence check can rewrite the instruction pointer, and
  exception delivery can redirect a thread from restricted mode to normal
  mode. The caller must load the user registers from the frame.
* User registers that are not in the frame, such as the floating-point
  registers, might have changed as well. The suspend handler reloads them
  from a copy that a debugger can write.
* The thread might be running on a different CPU than when the caller called
  PPS.
* `THREAD_FLAG_RESTRICTED_KICK_PENDING` might be set.

The caller must then enter user mode without enabling interrupts and without
doing anything that can reschedule. On x86-64, `exception_handler()` checks
with a debug assertion that interrupts are disabled when it returns.

### Paths that do not return

PPS does not return to its caller in the following cases:

* The thread has `THREAD_SIGNAL_KILL` set. PPS calls `current_exit()`.
* The thread is killed while it suspends or while it is suspended.
  `current_do_suspend()` returns `SuspendOutcome::Killed`, and PPS calls
  `current_exit(0)`.
* Delivery of a policy exception ends without resuming the thread.
  `dispatch_user_exception()` exits the thread.
* A restricted kick takes the thread out of restricted mode. PPS enters normal
  mode directly.

## Signals

The signal word is the `signals` field of `Thread`, a 32-bit atomic with one
bit per signal. Its type, `RelaxedAtomicU32`, uses relaxed ordering for every
access. The word records that a signal is pending, not how many times it was
raised.

The signals and the code that raises them are:

* `THREAD_SIGNAL_KILL`: `ThreadPtr::kill()`, called from another thread or
  from the thread itself, and `current_kill()`, called by the thread itself.
* `THREAD_SIGNAL_SUSPEND`: `ThreadPtr::suspend()`.
* `THREAD_SIGNAL_POLICY_EXCEPTION`: `signal_policy_exception()`, which acts on
  the current thread. Syscall code, exception delivery, and the lockup
  detector call it. See [Policy exception](#policy-exception).
* `THREAD_SIGNAL_USER_EXCEPTION`: `signal_user_exception()`, called by
  `zx_thread_raise_exception()` on the current thread so `ZX_EXCP_USER` is
  delivered on syscall exit with general registers available. See
  [User exception](#user-exception).
* `THREAD_SIGNAL_POLICY_KILL`: `signal_policy_kill()`, called by the thread
  itself when it violates a job policy whose action is `ZX_POL_ACTION_KILL`.
* `THREAD_SIGNAL_RESTRICTED_KICK`: `ThreadPtr::restricted_kick()`, called from
  another thread or from the thread itself.
* `THREAD_SIGNAL_CHECK_RSEQ`: the scheduler, each time it switches to a thread
  that has a restartable sequence registered, and `zx_thread_set_rseq()` when
  it registers one.
* `THREAD_SIGNAL_SAMPLE_STACK`: `signal_sample_stack()`, a timer callback that
  runs in interrupt context and signals whichever thread is current.

Outside kernel unit tests, two rules govern how bits are cleared:

* `THREAD_SIGNAL_KILL` is never cleared.
* `THREAD_SIGNAL_SUSPEND` is the only bit that another thread clears.
  `ThreadPtr::resume()` clears it to cancel a suspend that has not taken
  effect. Every other clear happens on the thread itself, inside
  [`thread/signals.rs`][thread-signals-rs] (either via PPS or via
  `current_suspend_if_pending()` during exception waits).

## Processing loop

The following outline shows the structure of PPS. It is a summary, not the code:

```none
process_pending_signals(source, gregs):
  debug_assert(interrupts are disabled)
  if (load(signals) == 0):
    return

  // The rest is process_pending_signals_slow().
  while ((snapshot = load(signals)) != 0):
    if (snapshot & KILL):              exit the thread
    if (snapshot & (POLICY_EXCEPTION | USER_EXCEPTION)):
                                       clear the bit; dispatch the exception; continue
    if (snapshot & POLICY_KILL):       clear the bit; kill the process
    if (snapshot & SUSPEND):           suspend until resumed (or exit if killed)
    if (snapshot & RESTRICTED_KICK):   clear the bit; record the kick
    if (snapshot & CHECK_RSEQ):        clear the bit; check the sequence
    if (snapshot & SAMPLE_STACK):      first time: sample; later: clear the bit

  if (a kick was recorded):
    if (the thread is still in restricted mode):
      leave restricted mode
    else:
      keep the kick pending for the next entry to restricted mode
```

The loop follows these rules:

* **One snapshot per iteration.** PPS loads the signal word once per
  iteration, in the loop condition, with interrupts disabled. That snapshot
  selects the handlers that run in the iteration. Some handlers load the word
  again to decide what to do.
* **Fixed order.** Handlers run in the order shown. Kill comes first because
  the thread is about to terminate, which makes handling any other signal
  pointless.
* **Stale snapshots are tolerated.** A signal raised after the load waits for
  the next iteration. The one exception is kill, which `current_do_suspend()`
  tests again. The policy/user exception handler also restarts the loop
  (`continue`) after delivery, so any `THREAD_SIGNAL_SUSPEND` already processed
  during the exception wait (or any newly raised `THREAD_SIGNAL_KILL`) is
  observed from a fresh load. A signal cleared after the load still reaches its
  handler. Only `THREAD_SIGNAL_SUSPEND` can be in that state, because it is the
  only bit that another thread clears. `current_do_suspend()` tests the bit
  again under the thread's lock before it blocks.
* **Interrupts are disabled between handlers.** A handler that enables
  interrupts disables them again before the next handler runs.
* **Exit only on zero.** The loop ends only when a load returns zero.
* **Some handlers require a user thread.** The policy exception, user
  exception, policy kill, and restartable sequence handlers assert that the
  thread has a `ThreadDispatcher`. The other handlers accept a thread without
  one.

The following table summarizes what each handler can do:

| Handler              | Enables interrupts | Can block | Returns to the loop |
| -------------------- | ------------------ | --------- | ------------------- |
| Kill                 | Yes                | Yes       | Never               |
| Policy exception     | Yes                | Yes       | Unless it exits     |
| User exception       | Yes                | Yes       | Always              |
| Policy kill          | Yes                | Yes       | Always              |
| Suspend              | Yes                | Yes       | Unless killed       |
| Restricted kick      | No                 | No        | Always              |
| Restartable sequence | No                 | No        | Always              |
| Stack sample         | First run          | First run | Always              |

The stack sample handler enables interrupts and can block only the first time
that it runs in a call to PPS.

## Invariants

### No entry to user mode with a signal pending

A thread enters user mode only after it observes, with interrupts disabled, that
no signals are pending. Interrupts stay disabled from that observation until
the thread is in user mode. The one exemption is a path that keeps interrupts
disabled from kernel entry to user mode, does not reschedule, and raises no
signal. [Other paths into user mode](#other-paths-into-user-mode) lists those
paths.

This invariant prevents what the code comments call a lost wakeup: a thread
that keeps running user code while a signal is pending. The reasoning depends
on which code raises the signal.

Kill, suspend, and restricted kick can be raised from another CPU. The raiser
sets the bit and reads the target's scheduler state while it holds the target
thread's lock.

If the target is running on another CPU, the raiser releases the lock and then
sends an interprocessor interrupt (IPI) to that CPU. The target takes the IPI
in one of two places:

* In kernel mode, before the target disables interrupts for its final load.
  An interrupt handler calls PPS only if the interrupt came from user mode, so
  this handler leaves the signal alone. The final load comes later and sees
  the bit.
* In user mode. If the target has already disabled interrupts for its final
  load, the IPI stays pending until the return to user mode enables
  interrupts. The interrupt handler calls PPS, which sees the bit.

If the target is not running, the raiser sends no IPI. Such a target is
switched out somewhere in the kernel, and every path from there to user mode
loads the signal word after the target runs again. The scheduler holds the
target's lock while it switches the target in, which orders the raiser's store
before that load.

Suppose instead that the target enabled interrupts between its final load and
the return to user mode. Two failures become possible:

* The IPI arrives while the target is still in kernel mode. The interrupt
  handler leaves the signal alone, and no load follows. The target then enters
  user mode with the signal pending.
* The target is preempted. A raiser that finds the target not running sends no
  IPI. When the target runs again, it enters user mode with the signal pending.

In both cases, the target runs user code with the signal pending until it next
enters the kernel for an unrelated reason.

The other signals are raised on the target's own CPU while the target is in the
kernel. So are kill and restricted kick when a thread raises them on itself.
The target raises the signal itself, or an interrupt handler does, or the
scheduler does as it switches to the target. None of these can happen after the
final load, because interrupts are disabled and the target does not reschedule.
An interrupt handler can also raise a signal for an interrupt that arrives in
user mode. Every handler that does so ends with a call to PPS, which processes
the signal before the thread runs user code again.

The argument for signals raised from another CPU depends on two conditions that
the code does not state as requirements:

* The raiser sends the IPI whenever the target is running. The code comments
  disagree about this IPI. A comment in `ThreadPtr::suspend_or_kill_internal()`
  describes it as not essential, because the target otherwise handles the
  signal at its next timer interrupt or syscall. A comment in
  `ThreadPtr::restricted_kick()` says that without the IPI, no upper bound
  applies to how long the target takes to process the signal.
* A load of the signal word that the target makes after it takes the IPI
  observes the bit. Relaxed ordering on the signal word does not guarantee
  this by itself. See the question about memory ordering in
  [Open questions](#open-questions).

This invariant places the following requirements on the code:

* A caller disables interrupts before it calls PPS and keeps them disabled
  until the thread is in user mode.
* A caller that tests the signal word to skip PPS does so after it disables
  interrupts. `do_syscall_post()` does this.
* An interrupt handler performs pending preemption before it calls PPS, not
  after.
* A handler inside PPS that enables interrupts runs inside the loop, so that
  the loop condition loads the signal word again.
* Code after the loop keeps interrupts disabled. Leaving restricted mode
  belongs there because it is itself an entry into user mode.

### Each iteration consumes its snapshot

By the end of an iteration, the thread has exited, jumped back to the top of
the loop after clearing a policy or user exception bit, or cleared every bit in
the snapshot. In the policy/user exception case, any remaining bits from the
previous snapshot are re-loaded on the next iteration. Otherwise, the loop runs
again only if a signal was raised during the iteration. Two requirements follow:

* PPS must handle every signal bit that can be set. A bit that no handler
  clears keeps the loop running forever with interrupts disabled.
* A handler must not be able to keep the loop running without bound. Any
  signal can be raised again while the loop runs, which makes the loop run
  another iteration. For most signals, that takes a new request from another
  thread or a context switch. Stack sample and policy exception are
  different, because a timer or the work of their own handler can raise them
  again.

The stack sample handler limits itself to one sample per call to PPS. See
[Stack sample](#stack-sample).

In each iteration, the policy exception handler waits for an exception handler
to respond, exits the thread, or redirects the exception to the thread's
normal-mode code. The redirect takes the thread out of restricted mode, so it
happens at most once in a call to PPS. Each further iteration therefore needs
a response from an exception handler. See
[Policy exception](#policy-exception).

Except for kill, which is never cleared, a handler clears its bit before it
does the work that the signal requests. If the signal is raised again while
the handler runs, the loop runs another iteration and the signal is not lost.
Two handlers differ in detail:

* The suspend handler prepares first. `current_do_suspend()` clears the bit
  under the thread's lock immediately before the thread blocks.
* The stack sample handler discards a signal that is raised again during its
  work, on purpose.

### Kill takes priority

PPS never returns after it loads a signal word that has `THREAD_SIGNAL_KILL`
set. Three facts ensure this:

* The bit is never cleared, so the loop cannot end while the bit is set.
* PPS tests kill first in every iteration.
* `current_do_suspend()` tests kill under the thread's lock before it blocks
  and again when it wakes, returning `SuspendOutcome::Killed` so PPS exits
  immediately without running later handlers (and
  `ExceptionDispatcher::wait_for_handle_close()` unwinds to exit).
  `ThreadPtr::kill()` unblocks a suspended thread so that the second test runs.

### A stopped thread exposes its registers

While another thread can observe this thread as suspended or in an exception,
this thread's user registers are saved where a debugger can reach them. Each
stop is bracketed. The registers become available before the stop becomes
visible, and they are withdrawn after the stop ends. On entry to PPS and on
return from it, nothing is exposed.
[Register state exposure](#register-state-exposure) describes the mechanism.

### The thread lock is held only briefly

The body of `process_pending_signals_slow()` takes the current thread's lock
only while interrupts are disabled, and only for the following purposes:

* To install or remove the `suspended_general_regs` pointer.
* To save or restore the user state. The user state consists of user-visible
  registers, such as the floating-point registers, that are in the hardware
  registers and not in the register frame.
* To read the policy exception code and data.

The body never holds the lock while it enables interrupts or calls a function
that blocks.

The functions that the body calls take the lock for their own purposes. For
example, `current_do_suspend()` takes the lock to test kill and suspend, and
it holds the lock while it marks the thread as suspended and enters the
scheduler.

### Leaving restricted mode waits for the loop

When PPS handles a restricted kick for a thread in restricted mode, it records
the decision in a local variable and continues the loop. PPS leaves restricted
mode only after the loop ends. This order processes every other pending signal
first. It also places the transition, which enters user mode, after the final
load of the signal word.

The thread can leave restricted mode inside the loop after PPS records the
decision. The policy exception handler causes this when it delivers an
exception to a thread in restricted mode. See
[Policy exception](#policy-exception). PPS therefore checks the thread's mode
again after the loop. If the thread is no longer in restricted mode, PPS
discards the decision and sets `THREAD_FLAG_RESTRICTED_KICK_PENDING`, so that
the kick takes effect at the next `zx_restricted_enter()`. According to the
comment on the check, leaving restricted mode a second time would overwrite
the saved restricted-mode registers.

The description of the change that added the check states that no test
reproduces this sequence. See https://fxrev.dev/1975954.

## Signal handlers

### Kill

PPS handles `THREAD_SIGNAL_KILL` in the following steps:

1. If the thread has a `ThreadDispatcher`, PPS takes the thread's lock and
   installs the `suspended_general_regs` pointer.
2. PPS enables interrupts. `current_exit()` requires interrupts to be enabled
   for a thread that has a `ThreadDispatcher`.
3. PPS calls `current_exit(0)`, which does not return.

PPS does not clear the bit, and it does not remove the pointer. The register
frame stays valid because `current_exit()` never returns.

`current_exit()` sends a `ZX_EXCP_THREAD_EXITING` exception to an attached
debugger. According to the comment in PPS, step 1 makes the general registers
available to the debugger during that exception. On this path, the thread is in
the exception only briefly. Because kill is pending, the thread sends the
exception but does not wait for a response, as
[Exception handling][exceptions] describes. A debugger can read the registers
only while the thread is in the exception.

PPS is not the only route to `current_exit()`. `zx_thread_exit()`,
`zx_process_exit()`, and exception delivery that starts in an architecture
exception handler all call it without PPS. On those routes, the
`suspended_general_regs` pointer is not installed.

### Policy exception

`signal_policy_exception()` raises `THREAD_SIGNAL_POLICY_EXCEPTION` on the
current thread to report a policy error. It has three kinds of callers:

* Syscall code, for errors such as a job policy violation or an invalid
  syscall. Raising a signal defers the exception until the syscall has unwound
  to the kernel boundary. According to the comment on
  `signal_policy_exception()`, the main purpose is to unwind the kernel stack
  first, so that the user's registers as of the syscall, including the
  callee-saved registers, are available.
* Exception delivery. Delivery writes a message to an exception channel, and a
  channel write raises a policy exception with the code
  `ZX_EXCP_POLICY_CODE_CHANNEL_FULL_WRITE` when too many messages are pending
  on the channel.
* The lockup detector, from the timer interrupt, and only when the
  `kernel.lockup-detector.fair-starvation-exception` boot option is set. The
  code is `ZX_EXCP_POLICY_CODE_SPIN_DETECTION`. See the
  [lockup detector README][lockup-detector].

The last two callers can raise the signal when no syscall is in progress. They
can also raise it while PPS is running. Exception delivery does so from inside
the policy exception handler, and the lockup detector does so during any
handler that enables interrupts.

`signal_policy_exception()` stores an exception code and data in the thread
while it holds the thread's lock. The thread has room for one pending policy
exception. A second call before PPS runs overwrites the first. The lockup
detector does not make the call if the signal is already pending.

PPS handles the signal in the following steps:

1. PPS clears the bit.
2. PPS takes the thread's lock, installs the `suspended_general_regs` pointer,
   and reads the code and data.
3. PPS enables interrupts and calls `dispatch_user_policy_exception()`. That
   function calls `dispatch_user_exception()` to deliver a
   `ZX_EXCP_POLICY_ERROR` exception. Delivery can wait for a handler's
   response.
4. PPS disables interrupts, takes the thread's lock, and removes the pointer.
5. PPS jumps back to the top of the loop (`continue`) so pending signals are
   re-loaded after exception delivery (which may have already processed
   `THREAD_SIGNAL_SUSPEND` or received `THREAD_SIGNAL_KILL`).

When both `THREAD_SIGNAL_POLICY_EXCEPTION` and `THREAD_SIGNAL_USER_EXCEPTION`
are set in the same snapshot, the policy exception runs first and the
`continue` leaves the user exception for the next iteration.

Step 3 does not return if delivery ends without resuming the thread. The
thread might be killed while it waits, a handler might ask for the thread to
exit, or, for a thread in normal mode, every handler might decline the
exception. In the last case, `dispatch_user_exception()` also kills the
process. In each case, it exits the thread. PPS asserts that a call that does
return reports success.

Step 3 can raise the signal that step 1 cleared, through either of the last
two callers. The loop then runs another iteration and delivers another policy
exception.

Step 3 can also move a thread from restricted mode to normal mode. If the
process debugger does not resolve an exception for a thread in restricted
mode, exception delivery redirects the exception to the thread's normal-mode
code and reports success. The redirect reads the restricted-mode registers
and rewrites the register frame through the `suspended_general_regs` pointer
that step 2 installs. A policy exception carries no register frame of its
own, so the redirect depends on step 2. The redirect also switches the thread
to its normal-mode address space and marks the thread as being in normal
mode. [Leaving restricted mode waits for the loop][restricted-exit-waits]
describes how PPS accounts for this change.

### User exception

`signal_user_exception()` raises `THREAD_SIGNAL_USER_EXCEPTION` on the current
thread when `zx_thread_raise_exception()` records a synthetic `ZX_EXCP_USER`
exception on `ThreadDispatcher`. Deferring delivery to PPS ensures that the
thread's general-purpose registers are available in `gregs` while stopped in
the exception (and if the thread is suspended while in the exception).

PPS handles `THREAD_SIGNAL_USER_EXCEPTION` in the same branch as
`THREAD_SIGNAL_POLICY_EXCEPTION`:

1. PPS clears the bit.
2. PPS takes the thread's lock and installs the `suspended_general_regs`
   pointer.
3. PPS enables interrupts, enters a scoped `DeferredDeleteGuard`, and calls
   `ThreadDispatcher::dispatch_user_exception_on_job_debugger()`, which sends
   `ZX_EXCP_USER` to attached job debuggers.
4. PPS disables interrupts, takes the thread's lock, and removes the pointer.
5. PPS jumps back to the top of the loop (`continue`) to reload the signal
   word.

Unlike `dispatch_user_policy_exception()`, delivery of `ZX_EXCP_USER` always
returns to PPS. If the thread was killed while waiting on a job debugger, step
5 reloads the signal word and the next iteration handles `THREAD_SIGNAL_KILL`
first.

### Policy kill

`signal_policy_kill()` raises `THREAD_SIGNAL_POLICY_KILL` when the thread
violates a job policy whose action is `ZX_POL_ACTION_KILL`. Killing the process
takes mutexes. According to the description of the change that added the
signal, the code that detects a violation could therefore not run where
blocking is not allowed, such as while holding a spinlock. That code now
raises the signal, and PPS performs the kill. See https://fxrev.dev/1618269.

PPS handles the signal in the following steps:

1. PPS clears the bit.
2. PPS enables interrupts and calls `ProcessDispatcher::kill()` on the current
   process with `ZX_TASK_RETCODE_POLICY_KILL`.
3. PPS disables interrupts.

`kill()` does not terminate the calling thread. It moves the process to the
dying state, which raises `THREAD_SIGNAL_KILL` on the started threads of the
process, including the caller. If the process is already dying, `kill()`
raises nothing, because the earlier transition raised the signal. PPS checks
with a debug assertion that the bit is set afterward. The thread exits the
next time that kill is tested. That test is in `current_do_suspend()` if the
same iteration handles a suspend, and otherwise at the top of the next
iteration.

### Suspend

For a thread that has a `ThreadDispatcher`, PPS handles `THREAD_SIGNAL_SUSPEND`
in the following steps:

1. PPS takes the thread's lock, installs the `suspended_general_regs` pointer,
   and saves the user state. PPS checks with a debug assertion that this call
   performed the save. State that was already saved likely indicates a
   mismatched save and restore elsewhere.
2. PPS enables interrupts, enters a scoped `DeferredDeleteGuard`, and calls
   `current_do_suspend()`.
3. After the `DeferredDeleteGuard` drops, if `current_do_suspend()` returned
   `SuspendOutcome::Killed`, PPS calls `current_exit(0)` directly while
   interrupts are still enabled and the register state remains exposed.
4. Otherwise (`SuspendOutcome::Resumed`), PPS disables interrupts, takes the
   thread's lock, restores the user state if step 1 saved it, and removes the
   pointer.

`current_do_suspend()` starts by calling `ThreadDispatcher::suspending()` if
the thread has a `ThreadDispatcher`, then repeats the following steps in a
loop:

1. It calls `drain_current()` to destroy any objects queued for deferred
   deletion (for example by `suspending()`) before the thread can block
   indefinitely.
2. It takes the thread's lock and loads the signal word. If kill is pending,
   it releases the lock and returns `SuspendOutcome::Killed`.
3. If the suspend bit is still set, it sets the thread's scheduler state to
   suspended, clears the bit, and reschedules. The thread blocks at this step
   until `ThreadPtr::resume()` or `ThreadPtr::kill()` unblocks it. If kill is
   pending when the thread wakes, `current_do_suspend()` releases the lock and
   returns `SuspendOutcome::Killed`.
4. It releases the lock.
5. If the thread has no `ThreadDispatcher`, it returns
   `SuspendOutcome::Resumed`. Otherwise, it calls
   `ThreadDispatcher::try_resuming()`. That call returns `true` if the thread
   transitioned to `Lifecycle::Running` or is already `Lifecycle::Dying`,
   causing `current_do_suspend()` to return `SuspendOutcome::Resumed`. If a new
   suspend token is active (`suspend_count > 0`), it keeps
   `Lifecycle::Suspended` and returns `false`, and `current_do_suspend()`
   repeats the loop.

Returning `SuspendOutcome::Killed` rather than calling `current_exit()` inside
`current_do_suspend()` lets callers with live stack state unwind cleanly.

`current_do_suspend()` has one other caller, via `current_suspend_if_pending()`:
`ExceptionDispatcher::wait_for_handle_close()` in
[`exception_dispatcher.rs`][exception-dispatcher-rs]. While a thread is blocked
waiting for an exception handler to close an exception handle (for any
exception other than `ZX_EXCP_THREAD_EXITING`, which masks
`THREAD_SIGNAL_SUSPEND` so a dying thread never suspends), a suspend request
interrupts `response_event.wait_mask()` with `Status::INTERRUPTED_RETRY`. The
thread cannot unwind to PPS while the exception handle is open in userspace
(policy and user exceptions are already running inside PPS, and process/thread
starting exceptions run before the first PPS call), nor can it safely defer
suspending until after `with_exception_context()` drops without flickering
`ZX_THREAD_SUSPENDED` or exposing unsaved registers. Instead,
`wait_for_handle_close()` calls `current_suspend_if_pending()`, which tests
`THREAD_SIGNAL_SUSPEND` and delegates to `current_do_suspend()` while
`with_exception_context()` keeps user registers exposed. If
`SuspendOutcome::Killed` is returned, `wait_for_handle_close()` returns
`ExceptionResponse::ThreadKilled` so exception delivery unwinds and drops its
references before exiting the thread.

`current_do_suspend()` clears the suspend bit before the thread blocks, so a
suspend request that arrives later sets the bit again. Two sequences deserve a
note:

* A new suspend token is opened while the thread is waking, before
  `try_resuming()` runs. `try_resuming()` sees `suspend_count > 0`, keeps
  `Lifecycle::Suspended`, and returns `false`. `current_do_suspend()` stays in
  its loop with user state still saved and `suspended_general_regs` still
  installed, and suspends again (or returns `SuspendOutcome::Killed`), avoiding
  a transient return to `Lifecycle::Running` or to the caller.
* `ThreadPtr::resume()` clears the bit after PPS takes its snapshot (or after
  a new suspend token is opened and closed before `current_do_suspend()`
  re-checks). PPS still runs its register-exposure steps;
  `current_do_suspend()` calls `suspending()` and `try_resuming()` without
  blocking.

A thread without a `ThreadDispatcher` has no user registers to expose. For such
a thread, PPS only enables interrupts, calls `current_do_suspend()`, exits if
`SuspendOutcome::Killed` is returned, and otherwise disables interrupts.
Because `current_do_suspend()` does not call `try_resuming()` and returns
`SuspendOutcome::Resumed` after step 4, a suspend request that arrives while
the thread is waking returns to PPS's outer loop and suspends on the next
iteration.

### Restricted kick

PPS clears `THREAD_SIGNAL_RESTRICTED_KICK` and then tests whether the thread is
in restricted mode. The test, `get_restricted_flag()`, reads the per-CPU flag
that the context switch keeps up to date for the current thread:

* If the thread is in restricted mode, PPS records that it must leave
  restricted mode after the loop ends.
* If the thread is in normal mode, PPS sets
  `THREAD_FLAG_RESTRICTED_KICK_PENDING`. The next call to
  `zx_restricted_enter()` that passes its checks consumes the flag. Instead of
  entering restricted mode, that call enters normal mode with
  `ZX_RESTRICTED_REASON_KICK`.

The handler does not enable interrupts.

After the loop, PPS checks the recorded decision against the thread's mode, as
[Leaving restricted mode waits for the loop][restricted-exit-waits]
describes. If the thread is still in restricted mode, PPS calls
`restricted_leave_iframe()` with the reason `ZX_RESTRICTED_REASON_KICK`. That
function saves the restricted-mode registers, switches the thread to its
normal-mode address space, and enters normal mode. It does not return.

On x86-64, the code calls `restricted_leave_syscall()` instead when PPS has a
syscall frame. That case appears to be unreachable. A syscall that is issued
in restricted mode leaves restricted mode on kernel entry, so PPS does not run
with a syscall frame while the thread is in restricted mode.

### Restartable sequence check

PPS clears `THREAD_SIGNAL_CHECK_RSEQ` and calls
`Thread::check_restartable_sequence()`. That function runs with interrupts
disabled, in the following steps:

1. It returns if the thread no longer has a restartable sequence registered.
2. It writes the current CPU number to the `cpu_id` field of the thread's
   `zx_rseq_t`.
3. It reads the user instruction pointer from the frame. If the instruction
   pointer lies inside the sequence, it rewrites the frame so that the thread
   resumes at the abort address of the sequence.

If the function cannot set the abort address, it increments the `rseq.bad_ip`
counter and leaves the frame unchanged. Only x86-64 can fail in this way. It
rejects an abort address that is not a canonical user address. On arm64 and
riscv64, the function writes the abort address into the frame without
checking it.

The scheduler raises the signal every time it switches to a thread that has a
sequence registered, and the loop does not end while a signal is pending. As a
result, no context switch separates the last check from the return of PPS, and
the `cpu_id` value is current when the thread enters user mode.

### Stack sample

The handler for `THREAD_SIGNAL_SAMPLE_STACK` does one of two things:

* The first time that it runs in a call to PPS, it enables interrupts, calls
  `current_do_sample_stack()`, and disables interrupts. Interrupts are enabled
  because the sampler reads the user stack, which can fault.
  `current_do_sample_stack()` returns if the bit is no longer set. Otherwise,
  it clears the bit and, for a thread that has a `ThreadDispatcher`, passes
  the frame to `ThreadSampler::sample_thread()`.
* Every later time, it only clears the bit.

The second case discards a signal that the sampling timer raised while
interrupts were enabled. The thread has not run user code since the first
sample, so another sample would show nothing new about where the thread was
executing. Before this rule existed, a sampling period shorter than the time
that one sample takes kept the loop running indefinitely. See
https://fxbug.dev/574912122.

## Register state exposure

While a thread runs in the kernel, its user registers are in two places:

* The general registers are in the register frame, which is the frame that
  `gregs` points to.
* The user state is in the hardware registers. Its contents depend on the
  architecture. It includes the floating-point and vector registers, and on
  arm64 and x86-64 the user thread pointer.

Two pieces of per-thread state make these registers available to a debugger:

* `suspended_general_regs`, in the architecture-specific part of the thread,
  points to the register frame. `set_suspended_general_regs()` installs the
  pointer, and `reset_suspended_general_regs()` removes it. A debugger reads
  and writes the frame in place. On x86-64, a second field,
  `general_regs_source`, records the type of the frame.
* `user_state_saved` records that `save_user_state_locked()` copied the user
  state from the hardware registers into the thread. While the flag is set, a
  context switch away from the thread does not save that state again, so the
  values that a debugger writes survive. `restore_user_state_locked()` loads
  the state back into the hardware registers and clears the flag. On arm64
  and x86-64, it also loads the hardware debug registers from the thread.
  According to the code comments, saving does not copy the debug registers
  because the copy in the thread is authoritative.

`zx_thread_read_state()` and `zx_thread_write_state()` require the
`ThreadDispatcher` to be suspended or in an exception. The following table
shows which code provides the registers when PPS stops the thread:

| Stop             | General registers        | User state      |
| ---------------- | ------------------------ | --------------- |
| Suspend          | PPS installs and removes | PPS             |
| Policy exception | PPS installs and removes | Exception scope |
| User exception   | PPS installs and removes | Exception scope |

The exception scope is `with_exception_context()`. Exception delivery runs
inside it. It saves the user state on entry and restores that state on exit,
unless the state was already saved. Policy and user exceptions carry no
register frame in their exception context, which is why PPS installs the
general registers itself. See https://fxbug.dev/42105394.

The pointer is also installed on every path from PPS to `current_exit()` for a
thread that has a `ThreadDispatcher`. The kill handler installs it, and the
suspend and policy exception handlers have already installed it when they exit
the thread. The exception that `current_exit()` sends has its own exception
scope, which saves the user state unless the suspend handler already saved it.
[Kill](#kill) describes how long a debugger can use that exception.

For suspend, PPS and `current_do_suspend()` form the bracket in the following
order:

1. PPS installs the pointer and saves the user state.
2. `ThreadDispatcher::suspending()` marks the thread as suspended, unless the
   thread is already dying. From this step on, a debugger can read and write
   the registers.
3. The thread blocks until it is resumed or killed.
4. `ThreadDispatcher::try_resuming()` marks the thread as running (with the same
   exception) and returns `true`, or returns `false` if another suspend token
   is already active so step 3 repeats while `Lifecycle::Suspended`, the saved
   user state, and `suspended_general_regs` remain intact.
5. PPS restores the user state and removes the pointer.

On the PPS path, a thread that is killed exits directly after step 3 (once the
`DeferredDeleteGuard` drops), so steps 4 and 5 do not run for it.

When `ExceptionDispatcher::wait_for_handle_close()` calls
`current_suspend_if_pending()`, the enclosing `with_exception_context()` (and,
for policy and user exceptions, PPS's `set_suspended_general_regs()`) provides
steps 1 and 5. If the exception handle closes while the thread is suspended,
`with_exception_context()` remains live until `current_do_suspend()` returns,
so `ZX_THREAD_SUSPENDED` stays asserted and registers remain accessible across
exception exit.

Steps 2 and 4 take the dispatcher's lock, and the debugger entry points hold
the same lock while they access the registers. A debugger access therefore
cannot overlap step 1 or step 5.

## Other paths into user mode

Some paths enter user mode without calling PPS. Each one must uphold the
[first invariant][no-pending-signal] in another way. They include the
following:

* `zx_restricted_enter()` enters user mode from `restricted_enter()` in
  [`restricted.rs`][restricted-rs]. That function drains any queued deferred
  deletions while interrupts are enabled, then disables interrupts and tests the
  signal word. If a signal is pending, it enables interrupts and returns
  `ZX_ERR_INTERNAL_INTR_RETRY`, which the code spells
  `Status::INTERRUPTED_RETRY`. The syscall exit path then handles the signal
  as it does for any syscall, and the vDSO retries the call. Otherwise, it
  detaches the now-empty syscall `DeferredDeleteScope` and enters restricted
  mode, or normal mode if a kick is pending, without enabling interrupts.
* A syscall issued from restricted mode returns to normal mode through
  `syscall_from_restricted()` without testing the signal word. Interrupts stay
  disabled from kernel entry until the thread is back in user mode.
* The x86-64 non-maskable interrupt handler and the arm64 SError handler
  return to user mode without calling PPS. Neither handler enables interrupts.

The last two kinds of path fall under the exemption in the invariant. They
keep interrupts disabled from kernel entry to the return to user mode, they do
not reschedule, and they raise no signal. A signal that another CPU raises in
that time arrives with an IPI that is still pending when the thread enters
user mode.

## Open questions

Comments in the code mark several questions that bear on PPS as unresolved,
including the following:

* Whether PPS needs the thread's lock for the purposes listed in
  [The thread lock is held only briefly][thread-lock]. See
  https://fxbug.dev/42076855.
* What memory ordering the signal word requires. Every access uses relaxed
  ordering today. See https://fxbug.dev/42077109.
* What to do when the restartable sequence check cannot set the abort address.
  See https://fxbug.dev/449980934.
* How to provide general registers for exceptions that carry no register
  frame. See https://fxbug.dev/42105394.
* Whether `ThreadPtr::restricted_kick()` should skip the IPI for a target that
  is in a transient scheduler state, such as migration between CPUs, and rely
  on the scheduler instead. The comment gives no bug number.

## Changing this code

When you add a signal, check the following:

* The new bit is defined in `thread/mod.rs`, mirrored in `thread.h`, and
  asserted in `thread_ffi.cc`.
* The loop has a handler that clears the new bit.
* The handler clears the bit before it does its work, unless you intend to
  discard a signal that is raised again during the work.
* A handler that needs interrupts enabled enables them inside the loop, installs
  a scoped `DeferredDeleteGuard` if it can drop `Dispatcher` objects (and drops
  that guard before disabling interrupts), and disables interrupts before it
  finishes.
* A handler bounds its work per call to PPS if the source of its signal can
  raise the signal again while interrupts are enabled.
* A handler that makes the thread observable as stopped exposes the registers
  before the stop and withdraws them after.
* Code that raises the signal from another CPU sends an IPI when the target is
  running. Without the IPI, a signal that the target's final load misses waits
  for the target's next kernel entry.

Also check that the rest of the kernel treats the new bit as you intend. For
example:

* An interruptible block in a wait queue tests kill and suspend once, before
  the thread blocks. The caller can exclude either bit from the test. A block
  that is not interruptible tests nothing.
* `ThreadPtr::kill()` and `ThreadPtr::suspend()` are the only raisers that wake
  a blocked or sleeping thread, and they do so only if the wait is
  interruptible.
* `restricted_enter()` and an interruptible `sleep_etc()` return early if any
  bit is set when they test the word, so the syscall unwinds to PPS.

When you add a call site, or a path into user mode that does not call PPS, meet
the [caller contract](#caller-contract) and the requirements listed under
[No entry to user mode with a signal pending][no-pending-signal].

Keep new handler code in `process_pending_signals_slow()`. The entry point is
inlined into the trap and interrupt handlers, whose stack frames must stay
small.

[kernel-thread-signaling]: /docs/concepts/kernel/kernel_thread_signaling.md
[exceptions]: /docs/concepts/kernel/exceptions.md
[thread-mod-rs]: /zircon/kernel/kernel/thread/mod.rs
[thread-signals-rs]: /zircon/kernel/kernel/thread/signals.rs
[thread-lifecycle-rs]: /zircon/kernel/kernel/thread/lifecycle.rs
[thread-locked-rs]: /zircon/kernel/kernel/thread/locked.rs
[thread-h]: /zircon/kernel/include/kernel/thread.h
[thread-ffi-cc]: /zircon/kernel/kernel/thread_ffi.cc
[thread-dispatcher-cc]: /zircon/kernel/object/thread_dispatcher.cc
[exception-dispatcher-rs]: /zircon/kernel/object/exception_dispatcher.rs
[syscalls-rs]: /zircon/kernel/lib/syscalls/syscalls.rs
[restricted-rs]: /zircon/kernel/kernel/restricted.rs
[lockup-detector]: /zircon/kernel/lib/lockup_detector/README.md
[arm64-exceptions-s]: /zircon/kernel/arch/arm64/exceptions.S
[arm64-exceptions-rs]: /zircon/kernel/arch/arm64/src/exceptions.rs
[riscv64-exceptions-rs]: /zircon/kernel/arch/riscv64/src/exceptions.rs
[x86-syscall-s]: /zircon/kernel/arch/x86/syscall.S
[x86-exceptions-rs]: /zircon/kernel/arch/x86/src/exceptions.rs
[x86-exceptions-ffi-rs]: /zircon/kernel/arch/x86/src/exceptions_ffi.rs
[no-pending-signal]: #no-entry-to-user-mode-with-a-signal-pending
[thread-lock]: #the-thread-lock-is-held-only-briefly
[restricted-exit-waits]: #leaving-restricted-mode-waits-for-the-loop
