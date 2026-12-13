// Copyright 2016 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

use super::dispatcher::Dispatcher;
use super::exception_dispatcher::{ExceptionDispatcher, ExceptionResponse};
use super::job_dispatcher::JobDispatcher;
use super::thread_dispatcher::{AutoBlocked, Blocked, ExceptionDelivery, ThreadDispatcher};
use crate::arch_rs::{ArchExceptionContext, arch_dump_exception_context};
use crate::kernel::deferred_deleter::{DeferredDeleteGuard, DeferredDeleteScope, drain_current};
use crate::kernel::thread::with_exception_context;
use core::mem::MaybeUninit;
use core::ptr::NonNull;
use debug::ltracef;
use fbl::RefPtr;
use kprint::kprintln;
use zx_status::Status;
use zx_types::{
    ZX_EXCP_FATAL_PAGE_FAULT, ZX_EXCP_GENERAL, ZX_EXCP_HW_BREAKPOINT, ZX_EXCP_POLICY_ERROR,
    ZX_EXCP_PROCESS_STARTING, ZX_EXCP_SW_BREAKPOINT, ZX_EXCP_THREAD_EXITING,
    ZX_EXCP_THREAD_STARTING, ZX_EXCP_UNALIGNED_ACCESS, ZX_EXCP_UNDEFINED_INSTRUCTION,
    ZX_MAX_NAME_LEN, ZX_TASK_RETCODE_EXCEPTION_KILL, zx_status_t,
};

const LOCAL_TRACE: u32 = 0;

fn excp_type_to_string(type_: u32) -> &'static str {
    match type_ {
        ZX_EXCP_FATAL_PAGE_FAULT => "fatal page fault",
        ZX_EXCP_UNDEFINED_INSTRUCTION => "undefined instruction",
        ZX_EXCP_GENERAL => "general fault",
        ZX_EXCP_SW_BREAKPOINT => "software breakpoint",
        ZX_EXCP_HW_BREAKPOINT => "hardware breakpoint",
        ZX_EXCP_UNALIGNED_ACCESS => "alignment fault",
        ZX_EXCP_POLICY_ERROR => "policy error",
        ZX_EXCP_PROCESS_STARTING => "process starting",
        ZX_EXCP_THREAD_STARTING => "thread starting",
        ZX_EXCP_THREAD_EXITING => "thread exiting",
        _ => "unknown fault",
    }
}

#[inline]
fn has_restricted_in_thread_handler() -> bool {
    // SAFETY: `current_get()` returns the non-null `Thread*` of the currently executing thread.
    unsafe { crate::kernel::thread::in_restricted(crate::kernel::thread::current_get()) }
}

/// Outcome returned by [`exception_handler_worker`] describing how [`dispatch_user_exception`]
/// should proceed after walking the exception handler chain.
#[must_use]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ExceptionWorkerOutcome {
    /// A handler resolved the exception; resume the current thread.
    Resume,
    /// The current thread was killed (externally or via `ZX_EXCEPTION_STATE_THREAD_EXIT`).
    ThreadKilled,
    /// No handler resumed or killed the thread; terminate the process.
    TerminateProcess {
        /// When `Some(status)`, no handler processed the exception (or exception allocation
        /// failed), so diagnostics should be logged with `status`.
        unprocessed_status: Option<Status>,
    },
}

/// Dispatches `exception` for `thread` to each attached debugger channel on `job` in registration
/// order until one handles it or encounters a terminal response.
///
/// Returns `Delivered(TryNext)` if at least one debugger channel received the exception and all
/// delivered channels opted to continue, `Delivered(response)` if a channel handled or terminated
/// the thread, `DeliveryFailed(err)` if no channel accepted delivery and at least one send or
/// snapshot failed, or `NoHandler` if no valid debugger channels were attached.
///
/// # Safety
///
/// * `thread` must be the current user thread, stopped inside [`with_exception_context`] with user
///   register state saved.
/// * Interrupts are enabled, blocking is permitted (`!blocking_disallowed()`), and no spinlocks,
///   thread lock, dispatcher locks, lockdep-tracked locks, or active `ChainLockTransaction` are
///   held.
/// * No Rust reference (`&` or `&mut`) aliases any active `DeferredDeleteScope` on the calling
///   thread.
unsafe fn dispatch_to_all_job_debugger_channels_until_handled(
    job: &JobDispatcher,
    exception: &RefPtr<ExceptionDispatcher>,
    thread: &ThreadDispatcher,
) -> ExceptionDelivery {
    let mut outcome = ExceptionDelivery::NoHandler;

    let status = job.until_debug_exceptionate(|exceptionate| {
        // Destroy any objects queued for deferred destruction (for example, disconnected channels
        // pruned by `until_debug_exceptionate` or a peer-closed channel dropped by an earlier
        // debugger attempt) before waiting on the next debugger channel.
        // SAFETY: Caller guarantees blockable thread context with interrupts enabled, no locks or
        // active `ChainLockTransaction` held, and no aliasing Rust reference to any active
        // `DeferredDeleteScope`; `until_debug_exceptionate` drops its lock before invoking this
        // closure, and `handle_exception` releases every lock it takes before returning.
        unsafe { drain_current() };
        // SAFETY: Forwarded from this function's `# Safety` contract; `until_debug_exceptionate`
        // releases `job`'s lock before invoking this callback.
        match unsafe { thread.handle_exception(exceptionate, exception) } {
            ExceptionDelivery::Delivered(ExceptionResponse::TryNext) => {
                outcome = ExceptionDelivery::Delivered(ExceptionResponse::TryNext);
                false
            }
            ExceptionDelivery::Delivered(response) => {
                // Any response other than `TryNext` stops propagation (`Handled` resumes the
                // thread; `ThreadExit` and `ThreadKilled` are terminal).
                outcome = ExceptionDelivery::Delivered(response);
                true
            }
            ExceptionDelivery::DeliveryFailed(err) => {
                kprintln!(
                    concat!(
                        "KERN: Failed to deliver {:s} exception to job {:u} debugger ",
                        "in user thread {:u}.{:u} with status: {}",
                    ),
                    excp_type_to_string(exception.exception_type()),
                    job.get_koid(),
                    thread.process().get_koid(),
                    thread.get_koid(),
                    err.into_raw(),
                );
                if !outcome.was_delivered() {
                    outcome = ExceptionDelivery::DeliveryFailed(err);
                }
                false
            }
            ExceptionDelivery::NoHandler => false,
        }
    });

    if let Err(err) = status {
        kprintln!(
            "KERN: failed to allocate memory to notify job {:u} debuggers in {:u}",
            job.get_koid(),
            thread.process().get_koid(),
        );
        if !outcome.was_delivered() {
            outcome = ExceptionDelivery::DeliveryFailed(err);
        }
    }

    outcome
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ExceptionDeliveryMethod {
    FirstChanceDebugChannel,
    FirstChanceJobDebugChannel,
    RestrictedModeVectoredException,
    ThreadChannel,
    ProcessChannel,
    SecondChanceDebugChannel,
    JobDebugChannel,
    JobChannel,
}

/// Walks the ordered chain of exception handlers for `thread`.
///
/// This isn't an "iterator" in the pure Rust sense. We don't need all that
/// complexity. I just couldn't think of a better term.
///
/// Exception handlers are tried in the following order:
/// - debugger
/// - job debugger (for normal-mode exceptions, up to
///   `ZX_EXCEPTION_CHANNEL_JOB_DEBUGGER_MAX_COUNT` channels on the parent job)
/// - thread (or restricted mode in-thread vectored handler)
/// - process
/// - debugger (in dealing with a second-chance exception)
/// - job debugger (for second-chance exceptions, up to
///   `ZX_EXCEPTION_CHANNEL_JOB_DEBUGGER_MAX_COUNT` channels on the parent job)
/// - job (then its parent job's job debugger channels, then its parent job, and
///   so on up to the root job)
struct ExceptionHandlerIterator<'a> {
    thread: &'a ThreadDispatcher,
    exception: RefPtr<ExceptionDispatcher>,
    next_method: ExceptionDeliveryMethod,
    next_job: Option<RefPtr<JobDispatcher>>,
}

impl<'a> ExceptionHandlerIterator<'a> {
    fn new(thread: &'a ThreadDispatcher, exception: RefPtr<ExceptionDispatcher>) -> Self {
        Self {
            thread,
            exception,
            next_method: ExceptionDeliveryMethod::FirstChanceDebugChannel,
            next_job: None,
        }
    }

    /// Sends the exception to the next registered handler, starting with
    /// `ZX_EXCEPTION_CHANNEL_TYPE_DEBUGGER` (the process debug channel) on the first call.
    ///
    /// Returns [`ExceptionDelivery::Delivered`] if the exception was sent to a handler,
    /// [`ExceptionDelivery::DeliveryFailed`] if the final handler stage failed to send before
    /// delivery, or [`ExceptionDelivery::NoHandler`] when no more handlers remain. Do not call this
    /// function again after it returns `NoHandler` or `DeliveryFailed`.
    ///
    /// # Safety
    ///
    /// * `self.thread` must be the current user thread, stopped inside [`with_exception_context`]
    ///   with saved user state (and any non-null `suspended_general_regs` frame valid, writable,
    ///   and unaliased for the duration of the call).
    /// * Interrupts are enabled, blocking is permitted (`!blocking_disallowed()`), and no
    ///   spinlocks, thread lock, dispatcher locks, lockdep-tracked locks, or active
    ///   `ChainLockTransaction` are held.
    /// * No Rust reference (`&` or `&mut`) aliases any active `DeferredDeleteScope` on the calling
    ///   thread.
    unsafe fn next(&mut self) -> ExceptionDelivery {
        let mut last_undelivered = ExceptionDelivery::NoHandler;

        loop {
            // A handler may take arbitrarily long to respond, so before offering the exception to
            // the next one destroy whatever is queued for deferred destruction. In particular, when
            // the previous attempt found its channel peer-closed, `Exceptionate::send_exception`
            // dropped the kernel's endpoint: destroying that endpoint (and closing the handles in
            // its queued messages) must not wait for a later handler to resolve the exception.
            // SAFETY: Caller guarantees the current user thread in blockable thread context
            // (`!blocking_disallowed()`) with interrupts enabled, no spinlocks, lockdep-tracked
            // locks (hence none conflicting with queued object destructors), or active
            // `ChainLockTransaction` held, and no aliasing Rust reference to any active
            // `DeferredDeleteScope`; `handle_exception` releases every lock it takes before
            // returning, preserving this across iterations.
            unsafe { drain_current() };

            let delivery = match self.next_method {
                ExceptionDeliveryMethod::FirstChanceDebugChannel => {
                    // SAFETY: Forwarded from `next`'s `# Safety` contract.
                    let delivery = unsafe {
                        self.thread.handle_exception(
                            self.thread.process().debug_exceptionate(),
                            &self.exception,
                        )
                    };
                    if has_restricted_in_thread_handler() {
                        self.next_method = ExceptionDeliveryMethod::RestrictedModeVectoredException;
                    } else {
                        self.next_method = ExceptionDeliveryMethod::FirstChanceJobDebugChannel;
                    }
                    delivery
                }
                ExceptionDeliveryMethod::SecondChanceDebugChannel => {
                    // SAFETY: Forwarded from `next`'s `# Safety` contract.
                    let delivery = unsafe {
                        self.thread.handle_exception(
                            self.thread.process().debug_exceptionate(),
                            &self.exception,
                        )
                    };
                    self.next_method = ExceptionDeliveryMethod::JobDebugChannel;
                    self.next_job = Some(self.thread.process().job().clone());
                    delivery
                }
                ExceptionDeliveryMethod::RestrictedModeVectoredException => {
                    // SAFETY: Exception delivery runs on an initialized user thread.
                    let rs_ptr = unsafe { crate::kernel::thread::current_restricted_state() };
                    let rs_ptr = NonNull::new(rs_ptr)
                        .expect("restricted exception without bound RestrictedState");

                    let report =
                        self.exception.fill_report().expect("failed to fill exception report");
                    // SAFETY: `has_restricted_in_thread_handler()` verified that the current user
                    // thread is in restricted mode, `rs_ptr` is its bound `RestrictedState` with
                    // exclusive access, and caller guarantees the current thread is stopped inside
                    // `with_exception_context` with saved user state and no thread lock, spinlock,
                    // or active `ChainLockTransaction` held (`handle_exception` releases all locks
                    // before returning).
                    unsafe {
                        crate::kernel::restricted::redirect_restricted_exception_to_normal_mode(
                            rs_ptr, &report,
                        );
                    }

                    // Handle the exception on behalf of restricted mode.
                    //
                    // Note this implies that restricted exceptions can never propagate
                    // further and as such are ineligible for subsequent handlers.
                    return ExceptionDelivery::Delivered(ExceptionResponse::Handled);
                }
                ExceptionDeliveryMethod::ThreadChannel => {
                    // SAFETY: Forwarded from `next`'s `# Safety` contract.
                    let delivery = unsafe {
                        self.thread.handle_exception(self.thread.exceptionate(), &self.exception)
                    };
                    self.next_method = ExceptionDeliveryMethod::ProcessChannel;
                    delivery
                }
                ExceptionDeliveryMethod::ProcessChannel => {
                    // SAFETY: Forwarded from `next`'s `# Safety` contract.
                    let delivery = unsafe {
                        self.thread
                            .handle_exception(self.thread.process().exceptionate(), &self.exception)
                    };

                    // This state may change during the handling of the debugger exception
                    // channel. Accordingly, we check its value dynamically rather than caching it
                    // when the iterator is constructed.
                    if self.exception.is_second_chance() {
                        self.next_method = ExceptionDeliveryMethod::SecondChanceDebugChannel;
                    } else {
                        self.next_method = ExceptionDeliveryMethod::JobChannel;
                        self.next_job = Some(self.thread.process().job().clone());
                    }
                    delivery
                }
                ExceptionDeliveryMethod::FirstChanceJobDebugChannel => {
                    // We do not get a chance to handle restricted mode exceptions, so if we
                    // receive an exception here at all, it's from normal mode, which takes the
                    // standard path.
                    self.next_method = ExceptionDeliveryMethod::ThreadChannel;

                    // SAFETY: Forwarded from `next`'s `# Safety` contract (`self.thread` is the
                    // current user thread with saved user state, interrupts enabled, no locks or
                    // `ChainLockTransaction` held, and no aliasing reference to any active
                    // `DeferredDeleteScope`).
                    unsafe {
                        dispatch_to_all_job_debugger_channels_until_handled(
                            self.thread.process().job(),
                            &self.exception,
                            self.thread,
                        )
                    }
                }
                ExceptionDeliveryMethod::JobDebugChannel => {
                    let Some(job) = self.next_job.as_ref() else {
                        // Reached the root job and there was no handler.
                        return last_undelivered;
                    };
                    self.next_method = ExceptionDeliveryMethod::JobChannel;

                    // SAFETY: Forwarded from `next`'s `# Safety` contract (`self.thread` is the
                    // current user thread with saved user state, interrupts enabled, no locks or
                    // `ChainLockTransaction` held, and no aliasing reference to any active
                    // `DeferredDeleteScope`).
                    unsafe {
                        dispatch_to_all_job_debugger_channels_until_handled(
                            job,
                            &self.exception,
                            self.thread,
                        )
                    }
                }
                ExceptionDeliveryMethod::JobChannel => {
                    let job = self.next_job.take().expect("JobChannel without job");
                    // SAFETY: Forwarded from `next`'s `# Safety` contract.
                    let delivery = unsafe {
                        self.thread.handle_exception(job.exceptionate(), &self.exception)
                    };
                    self.next_method = ExceptionDeliveryMethod::JobDebugChannel;
                    self.next_job = job.parent().cloned();
                    delivery
                }
            };

            // Return to the caller once a handler was activated.
            if delivery.was_delivered() {
                return delivery;
            }
            last_undelivered = delivery;
        }
    }
}

/// Subroutine of [`dispatch_user_exception`] to simplify the code.
/// One useful thing this does is guarantee [`ExceptionHandlerIterator`] is properly destructed.
///
/// # Safety
///
/// The caller must ensure that:
/// * `thread` is the current user thread, stopped inside [`with_exception_context`] for `context`.
/// * If `context.frame` is non-null, it points to a valid, aligned, initialized, writable `Iframe`
///   that outlives this call without conflicting Rust references.
/// * Interrupts are enabled, blocking is permitted, and no spinlocks, thread lock, dispatcher
///   locks, lockdep-tracked locks, or active `ChainLockTransaction` are held.
/// * No Rust reference (`&` or `&mut`) aliases any active `DeferredDeleteScope` on the calling
///   thread.
unsafe fn exception_handler_worker(
    exception_type: u32,
    context: &ArchExceptionContext,
    thread: &ThreadDispatcher,
) -> ExceptionWorkerOutcome {
    let mut processed = false;

    // SAFETY: Discharged by this function's `# Safety` contract for `context.frame`.
    let report = unsafe { ExceptionDispatcher::build_arch_report(exception_type, context) };

    // SAFETY: `report` and `context` outlive `_exception_cleaner` below, which calls
    // `exception.clear()` on all exit paths before `report` goes out of scope.
    let Some(exception) = (unsafe {
        ExceptionDispatcher::create(
            RefPtr::from_ref(thread),
            exception_type,
            &report,
            core::ptr::from_ref(context),
        )
    }) else {
        core::hint::cold_path();
        // No memory to create the exception, we just have to drop it which
        // will kill the process.
        // TODO(https://fxbug.dev/42108776): remove this case.
        kprintln!(
            "KERN: failed to allocate memory for {:s} exception in user thread {:u}.{:u}",
            excp_type_to_string(exception_type),
            thread.process().get_koid(),
            thread.get_koid(),
        );
        return ExceptionWorkerOutcome::TerminateProcess {
            unprocessed_status: Some(Status::NO_MEMORY),
        };
    };

    // Most of the time we'll be holding the last reference to the exception
    // when this function exits, but if the task is killed we return ThreadKilled
    // without waiting for the handler which means someone may still have a
    // handle to the exception.
    //
    // For simplicity and to catch any unhandled status cases below, just clean
    // out the exception before returning no matter what.
    let _exception_cleaner = zr::defer(|| exception.clear());

    let mut iter = ExceptionHandlerIterator::new(thread, exception.clone());
    loop {
        // SAFETY: Caller guarantees `thread` (`iter.thread`) is the current user thread stopped
        // inside `with_exception_context` with saved user state, interrupts enabled, blocking
        // permitted, and no spinlocks, thread lock, dispatcher locks, lockdep-tracked locks, or
        // active `ChainLockTransaction` held (preserved across each `iter.next` iteration), and
        // no Rust reference aliasing any active `DeferredDeleteScope`.
        match unsafe { iter.next() } {
            ExceptionDelivery::Delivered(response) => {
                ltracef!("handler returned {:?}\n", response);
                match response {
                    ExceptionResponse::Handled => return ExceptionWorkerOutcome::Resume,
                    ExceptionResponse::TryNext => {
                        processed = true;
                    }
                    ExceptionResponse::ThreadExit => {
                        debug_assert!(thread.is_current());
                        ThreadDispatcher::kill_current();
                        return ExceptionWorkerOutcome::ThreadKilled;
                    }
                    ExceptionResponse::ThreadKilled => return ExceptionWorkerOutcome::ThreadKilled,
                }
            }
            ExceptionDelivery::DeliveryFailed(status) => {
                // Sending to the final handler stage failed before delivery. We still have no way
                // to handle the exception, so log the error and terminate the process.
                kprintln!(
                    concat!(
                        "KERN: Failed to deliver {:s} exception to exception handler ",
                        "in user thread {:u}.{:u} with status: {}",
                    ),
                    excp_type_to_string(exception_type),
                    thread.process().get_koid(),
                    thread.get_koid(),
                    status.into_raw(),
                );
                break;
            }
            ExceptionDelivery::NoHandler => break,
        }
    }

    // If we got here we ran out of handlers and nobody resumed the thread.
    ExceptionWorkerOutcome::TerminateProcess {
        unprocessed_status: (!processed).then_some(Status::NEXT),
    }
}

#[inline]
fn get_task_name(task: &Dispatcher) -> [u8; ZX_MAX_NAME_LEN] {
    let mut name = [0u8; ZX_MAX_NAME_LEN];
    let result = task.get_name(&mut name);
    // get_name cannot fail for a process or for a thread. We are processing an exception on the
    // current thread, so its state should remain RUNNING until we've decided to kill the thread
    // below.
    debug_assert!(result.is_ok());
    name
}

#[inline]
fn c_str_bytes(buf: &[u8; ZX_MAX_NAME_LEN]) -> &[u8] {
    let len = buf.iter().position(|&b| b == 0).unwrap_or(buf.len());
    &buf[..len]
}

/// Logs the exception type, thread/process names and koids, and architecture-specific register
/// state to the kernel console.
///
/// # Safety
///
/// The caller must ensure all preconditions of [`arch_dump_exception_context`] for `arch_context`.
unsafe fn dump_exception_context(
    exception_type: u32,
    thread: &ThreadDispatcher,
    pname: &[u8; ZX_MAX_NAME_LEN],
    arch_context: &ArchExceptionContext,
) {
    let tname = get_task_name(thread);
    kprintln!(
        "KERN: {:s} in user thread '{:s}' ({:u}) in process '{:s}'",
        excp_type_to_string(exception_type),
        c_str_bytes(&tname),
        thread.get_koid(),
        c_str_bytes(pname),
    );
    // SAFETY: Discharged by this function's `# Safety` contract.
    unsafe {
        arch_dump_exception_context(arch_context);
    }
}

/// Dispatches an exception to the appropriate handler. Called by arch code when it cannot handle
/// an exception.
///
/// If this returns `Ok(())`, the caller is expected to resume the thread "as if" nothing happened;
/// the handler is expected to have modified state such that resumption is possible.
///
/// If this returns `Err(Status::BAD_STATE)`, the current thread is not a user thread (i.e., not
/// associated with a `ThreadDispatcher`).
///
/// Otherwise, we cause the current thread to exit and do not return at all.
///
/// # Safety
///
/// The caller must ensure that:
/// * The calling CPU is executing at kernel privilege level (`CPL == 0` with `RFLAGS.DF == 0` on
///   x86-64, `EL1` on ARM64, `S-mode` on RISC-V) with its per-CPU state initialized and
///   `ConstructFirstThread` completed (`THREAD_RUNNING` current thread whose `KernelStack` metadata
///   is not concurrently modified), interrupts enabled, and blocking permitted.
/// * `arch_context` describes the current thread, and if `arch_context.frame` is non-null, it
///   points to a valid, aligned, initialized, writable `Iframe` that outlives this call without
///   conflicting Rust references (since [`with_exception_context`] exposes it to debugger reads and
///   writes, and on x86-64 if it is a kernel-mode frame within the current thread's kernel stack,
///   `[frame, min(frame + 256, stack_top))` is mapped).
/// * No thread lock, dispatcher lock, spinlock, lockdep-tracked lock, or active
///   `ChainLockTransaction` is held.
// TODO(dje): Support unwinding from this exception and introducing a different exception?
pub unsafe fn dispatch_user_exception(
    exception_type: u32,
    arch_context: &ArchExceptionContext,
) -> Result<(), Status> {
    ltracef!("type {}, context {:p}\n", exception_type, arch_context);
    let mut delete_scope = MaybeUninit::<DeferredDeleteScope>::uninit();
    // SAFETY: `delete_scope` is fresh stack storage and `_deferred_delete` drops at function exit
    // (or `current_exit` drains and detaches it on non-returning exit), and the caller guarantees
    // blockable thread context (`!blocking_disallowed()`) after `ConstructFirstThread` with
    // interrupts enabled and no locks held.
    let _deferred_delete = unsafe { DeferredDeleteGuard::enter(&mut delete_scope) };

    let Some(thread) = ThreadDispatcher::try_get_current() else {
        core::hint::cold_path();
        // The current thread is not a user thread; bail.
        return Err(Status::BAD_STATE);
    };

    // From now until the exception is resolved the thread is in an exception.
    let _by = AutoBlocked::new(Blocked::EXCEPTION);

    // We're about to handle the exception. Install `arch_context` on the current thread to make
    // its user register state available to debuggers and exception handlers while the thread is
    // "in exception".
    // SAFETY: `thread` was obtained from `ThreadDispatcher::try_get_current()` above so the
    // current thread is a user thread, the caller guarantees `arch_context` (and any non-null
    // `arch_context.frame`) is valid for the current thread without conflicting references and that
    // no thread lock, dispatcher lock, spinlock, or active `ChainLockTransaction` is held,
    // `with_exception_context` saves user state and releases the thread lock before invoking
    // `exception_handler_worker`, and `delete_scope` is only reached through `_deferred_delete`'s
    // raw pointer.
    let outcome = unsafe {
        with_exception_context(arch_context, || {
            exception_handler_worker(exception_type, arch_context, &thread)
        })
    };

    // If the thread wasn't resumed or explicitly killed, kill the whole process.
    // If the process is critical to the root job, any fatal exception merits
    // logging all the details available whether the thread was killed or no
    // handler processed it at all.
    let process = thread.process();
    match outcome {
        ExceptionWorkerOutcome::Resume => return Ok(()),
        ExceptionWorkerOutcome::ThreadKilled => {
            if process.critical_to_root_job() {
                // Terminating a critical process will likely reboot the system so dump some extra
                // diagnostics to assist in debugging.
                kprintln!("KERN: fatal exception in process critical to root job!");
                let pname = get_task_name(process);
                // SAFETY: Upholds the [`arch_dump_exception_context`] preconditions: this
                // function's `# Safety` contract gives a valid `arch_context` on a running user
                // thread with interrupts enabled, blocking permitted, and no locks or
                // `ChainLockTransaction` held, nothing above remains locked here, and
                // `delete_scope` is only reached through `_deferred_delete`'s raw pointer so no
                // Rust reference aliases the active `DeferredDeleteScope`.
                unsafe {
                    dump_exception_context(exception_type, &thread, &pname, arch_context);
                }
            }
        }
        ExceptionWorkerOutcome::TerminateProcess { unprocessed_status } => {
            let pname = get_task_name(process);

            if let Some(status) = unprocessed_status {
                // The exception was not handled. Normally, at least crashsvc would handle the
                // exception and make a smarter decision about what to do with it, but in case it
                // didn't, dump some info to the kernel logs.
                kprintln!("KERN: exception_handler_worker returned {}", status.into_raw());
                // SAFETY: Upholds the [`arch_dump_exception_context`] preconditions: this
                // function's `# Safety` contract gives a valid `arch_context` on a running user
                // thread with interrupts enabled, blocking permitted, and no locks or
                // `ChainLockTransaction` held, nothing above remains locked here, and
                // `delete_scope` is only reached through `_deferred_delete`'s raw pointer so no
                // Rust reference aliases the active `DeferredDeleteScope`.
                unsafe {
                    dump_exception_context(exception_type, &thread, &pname, arch_context);
                }
            }

            // This log message is load-bearing server-side as it's used to identify the
            // critical component responsible for the reboot.
            // Please notify //src/developer/forensics/OWNERS upon changing.
            kprintln!(
                "KERN: terminating process '{:s}' ({:u})",
                c_str_bytes(&pname),
                process.get_koid(),
            );
            process.kill(ZX_TASK_RETCODE_EXCEPTION_KILL);
        }
    }

    // Either the current thread or its whole process was killed, we can now stop
    // it from running.
    // SAFETY: Upholds the `ThreadDispatcher::exit_current` preconditions. This function's
    // `# Safety` contract gives a running user thread after `ConstructFirstThread` with
    // interrupts enabled, blocking permitted, and no locks or `ChainLockTransaction` held, and
    // nothing above is still locked here. `delete_scope` is only reached through
    // `_deferred_delete`'s raw pointer, so no Rust reference aliases the active scope.
    unsafe { ThreadDispatcher::exit_current() };
}

/// Prints the common architecture-independent fields in `arch_exception_context`.
pub fn dump_common_exception_context(context: &ArchExceptionContext) {
    // Print the common fields in arch_exception_context.
    //
    // In case of a page fault exception, the error code is typecast from zx_status_t to uint32_t
    // when populating user_synth_code. So also log the value typecast to zx_status_t to make
    // debugging easier.
    kprintln!(
        "synth_code {:u} ({}), synth_data {:u}",
        context.user_synth_code,
        context.user_synth_code as zx_status_t,
        context.user_synth_data,
    );
}
