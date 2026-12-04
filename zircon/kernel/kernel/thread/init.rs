// Copyright 2026 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

use super::current::current_get;
use super::lifecycle::{create_etc, current_exit, rust_thread_trampoline};
use super::{
    THREAD_FLAG_DETACHED, THREAD_FLAG_IDLE, Thread, ThreadListLockClass, ThreadPtr, thread_list,
    thread_lists_init,
};
use crate::arch_rs::enable_ints;
use crate::kconcurrent::{
    ChainLock, IRQ_SAVE_OPTION, NO_IRQ_SAVE_OPTION, clt_tag, single_chain_lock_guard,
    single_chain_lock_guard_owned,
};
use crate::kernel::idle_power_thread::{IdlePowerThread, State as IdlePowerState};
use crate::kernel::percpu::PerCpu;
use crate::kernel::scheduler;
use crate::kernel::scheduler_state::{IDLE_PRIORITY, ThreadStateKind};
use crate::kernel::types::{SMP_MAX_CPUS, cpu_num_t, cpu_num_to_mask};
use crate::ksync_kernel::IrqSavePolicy;
use core::ffi::c_void;
use core::mem::MaybeUninit;
use core::ptr::NonNull;
use ksync::LockToken;
use zx_types::{ZX_OBJ_TYPE_THREAD, ZX_TIME_INFINITE_PAST};

/// Formats `"<prefix><cpu_num>"` into a 16-byte buffer, truncating to at most 15 bytes plus a
/// trailing NUL byte, and returns the formatted byte slice (excluding the NUL terminator).
#[cold]
#[inline(never)]
pub(super) fn format_cpu_name<'a>(
    buf: &'a mut [u8; 16],
    prefix: &[u8],
    mut cpu_num: cpu_num_t,
) -> &'a [u8] {
    const { assert!(core::mem::size_of::<cpu_num_t>() == core::mem::size_of::<u32>()) };
    const MAX_LEN: usize = 15;

    let mut len = 0usize;
    for (&src, dst) in prefix.iter().zip(buf[..MAX_LEN].iter_mut()) {
        *dst = src;
        len += 1;
    }

    let mut digits = [0u8; 10];
    let mut start = digits.len();
    loop {
        start -= 1;
        // `digits` holds up to 10 decimal digits (`u32::MAX` is 10 digits), so `start < 10` on
        // every iteration.
        if let Some(slot) = digits.get_mut(start) {
            *slot = b'0' + (cpu_num % 10) as u8;
        }
        cpu_num /= 10;
        if cpu_num == 0 {
            break;
        }
    }

    if let Some(rest) = buf[..MAX_LEN].get_mut(len..)
        && let Some(digit_slice) = digits.get(start..)
    {
        for (&src, dst) in digit_slice.iter().zip(rest.iter_mut()) {
            *dst = src;
            len += 1;
        }
    }

    // `len <= MAX_LEN < buf.len()` is guaranteed by the zipped slices over `&mut buf[..MAX_LEN]`.
    if let Some(nul) = buf.get_mut(len) {
        *nul = 0;
    }
    buf.get(..len).unwrap_or(&[])
}

/// Thread entry point wrapper for secondary CPUs' per-CPU idle/power threads.
///
/// # Safety
///
/// Must be invoked exclusively as the entry point of a per-CPU kernel-only idle/power thread
/// (installed by [`create_idle_thread`] and verified by [`revive_idle_power_thread`]).
unsafe extern "C" fn idle_power_thread_entry(arg: *mut c_void) -> i32 {
    // SAFETY: Caller guarantees this runs exclusively as the entry point of a per-CPU kernel-only
    // idle/power thread.
    unsafe { IdlePowerThread::run(arg) }
}

/// Sets up the initial [`Thread`] for each CPU from its running state.
///
/// For the boot CPU (`IS_BOOT_CPU == true`), this must take care not to touch any global locks
/// when invoked by early init code that runs before global ctors are called. `THREAD_LIST` is
/// safe to mutate before global ctors are run.
///
/// For secondary CPUs (`IS_BOOT_CPU == false`), this must use normal locking to guard both this
/// [`Thread`] object and `THREAD_LIST`.
///
/// # Safety
///
/// - Interrupts must be disabled (`ints_disabled()`).
/// - On x86-64, `%gs.base` must be initialized to the calling CPU's `x86_percpu`; on ARM64 and
///   RISC-V, the architectural thread pointer must still point to the early-boot fake `arch_thread`
///   (or `t` itself on RISC-V secondary CPUs).
/// - `t` must be non-null, properly aligned to `align_of::<Thread>()`, and point to valid writable
///   storage for a [`Thread`] dedicated to the calling CPU (not concurrently accessed on any other
///   CPU and not already in `THREAD_LIST`) that remains pinned and live for as long as it stays
///   installed as the current thread / in `THREAD_LIST`.
/// - [`thread_lists_init`] must have completed.
/// - On the boot CPU (`IS_BOOT_CPU == true`), this must be called single-threaded on CPU 0 during
///   early boot after `PerCpu::initialize_boot()`, before global constructors or secondary CPUs.
/// - On a secondary CPU (`IS_BOOT_CPU == false`), `PerCpu::initialize_secondary_finish()` must
///   have completed on this CPU, and neither `Thread::get_list_lock()` nor any
///   `ChainLockTransaction` may be held.
/// - On ARM64 and RISC-V (whenever `tpidr_el1`/`tp` is updated, i.e., not already pointing to `t`
///   on RISC-V secondary CPUs), no call to [`current_get`] or
///   [`crate::arch_rs::get_current_thread`] may execute in the same post-inlining function as this
///   call (before or after), because those reads use `options(pure, nomem)` and require
///   `tpidr_el1`/`tp` to be invariant across their enclosing function.
unsafe fn construct_first_thread<const IS_BOOT_CPU: bool>(t: *mut Thread, name: &[u8]) {
    debug_assert!(crate::arch_rs::ints_disabled());
    debug_assert!(!t.is_null() && t.is_aligned());

    // TODO(https://fxbug.dev/584127903): On secondary CPUs (`IS_BOOT_CPU == false`), `t` already
    // holds a `Thread` (`Thread::create_empty*` on x86 and riscv64, or the prior exited bootstrap
    // `Thread` on arm64 restarts), and `init_in_place` overwrites `t` in place without running its
    // destructor (matching the pre-existing C++ placement-new `new (t) Thread(name)` behavior; all
    // architectures keep each secondary CPU's bootstrap `KernelStack` outside `t`, so `t`'s `stack`
    // is empty). Clean this up in a follow-up once the C++ port is complete.
    // SAFETY: Caller guarantees `t` points to properly aligned, writable, pinned storage for a
    // `Thread` dedicated to this CPU that is not concurrently accessed and not in any intrusive
    // list; any prior `Thread` state on secondary CPUs is intentionally overwritten in place
    // without running its destructor (see TODO above).
    unsafe { Thread::init_in_place(t.cast::<MaybeUninit<Thread>>(), name) };

    // Install the real thread pointer before any code that may consult
    // Thread::Current::Get(). Until this point the thread pointer refers to a
    // minimal fake arch_thread set up by early boot code (so that stack-protector
    // and safe-stack code can run), which is not a valid Thread.
    // SAFETY: Caller guarantees `t` is non-null, properly aligned to `align_of::<Thread>()`,
    // interrupts are disabled, early arch per-CPU / thread-pointer state is valid for this CPU,
    // and on ARM64/RISC-V no `current_get` / `arch_rs::get_current_thread` executes in the
    // caller's post-inlining function when `tpidr_el1`/`tp` is updated; `t` was just constructed
    // in place above and remains live while installed as this CPU's current thread. Neither
    // `construct_first_thread` nor any callee inlined into it calls `current_get` or
    // `arch_rs::get_current_thread`, and `arch_thread_construct_first` is `#[inline(never)]`.
    unsafe { crate::arch_rs::ops::thread_construct_first(t) };

    let finish_init = |list_token: &mut LockToken<'_, ThreadListLockClass>| {
        // `Relaxed` ordering suffices because `t` is not yet published in `THREAD_LIST` or visible
        // to any other CPU until the locks below are released (or secondary CPUs start).
        // SAFETY: `t` is this CPU's newly constructed initial thread (never joined); raw field
        // projection avoids forming a whole-struct `&Thread` across `initialize_first_thread(t)`.
        unsafe { (*t).flags.fetch_or(THREAD_FLAG_DETACHED) };

        // Set up the scheduler state.
        // SAFETY: Interrupts are disabled, `t` is this CPU's newly constructed initial `Thread`,
        // no whole-struct `&Thread` is live, the current CPU's `queue_lock_` is not held, and
        // either we are single-threaded on the boot CPU before global ctors or `_thread_guard`
        // holds `t`'s lock in an active `ChainLockTransaction`.
        unsafe { scheduler::Scheduler::initialize_first_thread(t) };

        // Start out with preemption disabled to avoid attempts to reschedule until
        // threading is fully enabled.  This simplifies code paths shared between
        // initialization and runtime (e.g. logging).  Preemption is enabled when the
        // idle thread for the current CPU is ready.
        // SAFETY: `t` was just constructed in place above; raw field projection avoids forming a
        // whole-struct `&Thread`.
        unsafe { (*t).preemption_state.preempt_disable() };

        // Push onto the global thread list after the Thread has been fully initialized (and, for
        // secondary CPUs, with all the locks still held).
        // SAFETY: `thread_lists_init()` has completed, `t` is a valid pinned static/per-CPU
        // `Thread` not currently in `THREAD_LIST`, and `list_token` either represents exclusive
        // early-boot CPU 0 access or proves `Thread::get_list_lock()` is held.
        unsafe { thread_list(list_token).push_front_raw(NonNull::new_unchecked(t)) };
    };

    if IS_BOOT_CPU {
        // Appear to take all the locks that the secondary CPUs actually will, without touching
        // any global locks before global ctors are called.
        // SAFETY: Boot CPU early init runs single-threaded on CPU 0 before secondary CPUs exist.
        let mut list_token = unsafe { LockToken::<ThreadListLockClass>::new() };
        finish_init(&mut list_token);
    } else {
        // The guard members actually hold all the necessary locks: global thread list lock first,
        // then the thread's lock.
        ksync::lock!(let mut list_guard = Thread::get_list_lock().lock_policy::<IrqSavePolicy>());
        // SAFETY: Project only `t`'s `lock` field without forming a whole-struct `&Thread` across
        // `initialize_first_thread(t)` or `push_front_raw`. No `ChainLockProof`, `OwnerGuard`,
        // `OwnedSingleChainLockScope`, or `ThreadLockGuard` for `t` is live, and the returned
        // `&ChainLock` is only passed to `single_chain_lock_guard!`.
        let lock: &ChainLock = unsafe { (*Thread::lock_ptr(t)).as_chain_lock() };
        single_chain_lock_guard!(
            _thread_guard,
            NO_IRQ_SAVE_OPTION,
            lock,
            clt_tag!("thread_construct_first")
        );
        finish_init(list_guard.as_mut().token_mut());
    }
}

/// Initializes the threading system.
///
/// This function is called once, from `lk_main()`.
///
/// # Safety
///
/// The caller must ensure that:
///
/// - This function is called at most once, on the boot CPU (`curr_cpu_num() == 0`) with interrupts
///   disabled and early arch thread-pointer / `%gs.base` state initialized, during single-threaded
///   early boot before global constructors, threading, or secondary CPUs are active.
/// - On ARM64 and RISC-V, no call to [`current_get`] or [`crate::arch_rs::get_current_thread`]
///   executes in the same post-inlining function as this call (before or after), because this
///   updates `tpidr_el1`/`tp` while those reads use `options(pure, nomem)` (callers must isolate
///   any post-init continuation behind an `#[inline(never)]` boundary, e.g.
///   `lk_main_post_thread_init`).
#[inline(never)]
pub unsafe fn init_early() {
    debug_assert!(crate::arch_rs::curr_cpu_num() == 0);

    // Initialize the thread lists. This needs to be done manually now, since initial thread code
    // manipulates the lists before global constructors are run.
    // SAFETY: Called once during single-threaded early boot on CPU 0 before any threads are
    // inserted into `THREAD_LIST` or `MIGRATE_LIST`.
    unsafe { thread_lists_init() };

    // Init the boot percpu data.
    // SAFETY: Called once on CPU 0 with interrupts disabled during single-threaded early boot
    // prior to any concurrent per-CPU accesses.
    unsafe { PerCpu::initialize_boot() };

    // create a thread to cover the current running state
    // SAFETY: `PerCpu::initialize_boot()` just initialized CPU 0's `PerCpu`.
    let t = unsafe { PerCpu::get(0) }.idle_power_thread.thread_ptr();
    // SAFETY: Interrupts are disabled, early arch thread-pointer / `%gs.base` state is valid,
    // `t` points to CPU 0's pinned, uninitialized `'static` `IdlePowerThread` `Thread` storage
    // inside `PerCpu`, `thread_lists_init()` and `PerCpu::initialize_boot()` have completed, and
    // we are running single-threaded on CPU 0 before global constructors or secondary CPUs.
    // `init_early` is `#[inline(never)]` and neither it nor any callee inlined into it calls
    // `current_get` or `arch_rs::get_current_thread`, and the caller guarantees the same for its
    // own post-inlining function.
    unsafe { construct_first_thread::<true>(t, b"bootstrap") };
}

/// Creates an idle thread for a secondary CPU.
///
/// # Safety
///
/// `cpu_num` must be in `1..SMP_MAX_CPUS` and `< PerCpu::processor_count()`, and this function
/// must be called at most once per secondary CPU before that CPU starts executing, from a context
/// where blocking is permitted with no active `ChainLockTransaction`.
pub unsafe fn create_idle_thread(cpu_num: cpu_num_t) -> Option<ThreadPtr> {
    debug_assert!(cpu_num != 0 && (cpu_num as usize) < SMP_MAX_CPUS);

    let mut name_buf = [0u8; 16];
    let name = format_cpu_name(&mut name_buf, b"idle ", cpu_num);

    let profile = scheduler::BaseProfile::new_fair(IDLE_PRIORITY);
    // SAFETY: Caller guarantees `cpu_num < PerCpu::processor_count()` and this CPU's idle thread
    // has not yet been created.
    let idle_thread_ptr = unsafe { PerCpu::get(cpu_num) }.idle_power_thread.thread_ptr();
    // SAFETY: `idle_thread_ptr` points to aligned, default-constructed `Thread` storage inside
    // `'static` `PerCpu` that lives forever (never destroyed automatically) and is initialized at
    // most once per secondary CPU; `idle_power_thread_entry` is valid for this per-CPU idle/power
    // thread; and blocking is permitted with no active `ChainLockTransaction`.
    let Ok(t) = (unsafe {
        create_etc(
            idle_thread_ptr,
            name,
            Some(idle_power_thread_entry),
            core::ptr::null_mut(),
            &profile,
            None,
        )
    }) else {
        return None;
    };

    {
        let t_raw = t.as_raw();
        // SAFETY: Project only `t_raw`'s `lock` field without forming a whole-struct `&Thread`
        // across `unblock_idle(t_raw)`. `t` was just constructed by `create_etc` and has not been
        // started yet, no `ChainLockProof` or guard for it is live, and the returned `&ChainLock`
        // is only passed to `single_chain_lock_guard!`.
        let lock: &ChainLock = unsafe { (*Thread::lock_ptr(t_raw)).as_chain_lock() };
        single_chain_lock_guard!(
            _guard,
            IRQ_SAVE_OPTION,
            lock,
            clt_tag!("Thread::CreateIdleThread")
        );

        // `Relaxed` ordering suffices because `flags` is published by `_guard` and `queue_lock` in
        // `unblock_idle` before any CPU can observe this idle thread.
        // SAFETY: `_guard` holds `t_raw`'s lock exclusively in an active `ChainLockTransaction`,
        // and raw field projections avoid forming a whole-struct `&Thread` across `unblock_idle`.
        unsafe {
            (*t_raw).flags.fetch_or(THREAD_FLAG_IDLE | THREAD_FLAG_DETACHED);
            let ss = (*t_raw).scheduler_state.get().cast::<scheduler::SchedulerState>();
            (*ss).hard_affinity = cpu_num_to_mask(cpu_num);
            // SAFETY: `_guard` holds `t_raw`'s lock with interrupts disabled in an active
            // `ChainLockTransaction`, `THREAD_FLAG_IDLE` and single-CPU `hard_affinity` were just
            // set, and the target scheduler's `queue_lock_` is not held.
            scheduler::unblock_idle(t_raw);
        }
    }
    Some(t)
}

/// Revives the idle/power thread for the given CPU so that it starts fresh after halting while
/// taking the CPU offline. Most state is preserved, including stack memory locations (useful for
/// debugging) and accumulated runtime stats.
///
/// # Safety
///
/// - `cpu_num` must be in `1..SMP_MAX_CPUS` and `< PerCpu::processor_count()`.
/// - `cpu_num`'s idle/power thread must have been created by [`create_idle_thread`], must
///   currently be halted (not running on any CPU) after taking `cpu_num` offline, and no
///   `PreemptDisabledToken` for it may be live.
/// - No `ChainLockTransaction` may be active on the calling CPU
///   (`TA_EXCL(chainlock_transaction_token)`).
#[cold]
unsafe fn revive_idle_power_thread(cpu_num: cpu_num_t) {
    debug_assert!(cpu_num != 0 && (cpu_num as usize) < SMP_MAX_CPUS);
    // SAFETY: Caller guarantees `cpu_num < PerCpu::processor_count()` and its idle/power `Thread`
    // was previously created and is currently halted.
    let thread_ptr = unsafe { PerCpu::get(cpu_num) }.idle_power_thread.thread_ptr();
    // SAFETY: `thread_ptr` points to the per-CPU idle/power `Thread` constructed at boot, which
    // lives forever.
    let thread = unsafe { &*thread_ptr };

    single_chain_lock_guard_owned!(
        guard,
        thread,
        IRQ_SAVE_OPTION,
        clt_tag!("Thread::ReviveIdlePowerThread")
    );

    debug_assert!(thread.is_idle());
    debug_assert!(guard.proof().hard_affinity() == cpu_num_to_mask(cpu_num));
    debug_assert!(thread.task_state.entry().is_some_and(|e| {
        core::ptr::fn_addr_eq(
            e,
            idle_power_thread_entry as unsafe extern "C" fn(*mut c_void) -> i32,
        )
    }));

    // SAFETY: Early CPU 0 architectural initialization has completed, `thread_ptr` is a live,
    // halted per-CPU idle/power `Thread` whose lock is held exclusively by `guard` with an
    // initialized, aligned kernel stack, and `rust_thread_trampoline` is a valid non-returning
    // trampoline.
    unsafe {
        crate::arch_rs::ops::thread_initialize(
            thread_ptr,
            rust_thread_trampoline as *const () as usize,
        );
    }
    // SAFETY: Caller guarantees the idle/power thread is halted (not running on any CPU), `guard`
    // holds its thread lock exclusively, and no `PreemptDisabledToken` for it is live.
    unsafe { thread.preemption_state.reset() };
}

/// The last routine called on the secondary CPU's bootstrap thread.
///
/// # Safety
///
/// Must be called at the end of a secondary CPU's bringup on its initial bootstrap thread after
/// [`secondary_cpu_init_early`] has completed and its idle/power thread has been created via
/// [`create_idle_thread`], with `blocking_disallowed()` true and no locks or
/// `ChainLockTransaction` held.
pub unsafe fn secondary_cpu_entry() -> ! {
    debug_assert!(crate::arch_rs::blocking_disallowed());

    // SAFETY: This secondary CPU's scheduler has been initialized, `queue_lock_` is not held, and
    // this bootstrap thread is hard-pinned to the current CPU (so it cannot migrate).
    unsafe { scheduler::Scheduler::set_curr_cpu_active(true) };

    let current_cpu = PerCpu::get_current();

    // Signal the idle/power thread to transition to active but don't wait for it, since it cannot
    // run until this thread either blocks or exits below. The idle thread will run immediately
    // upon exit and complete the transition, if necessary.
    // SAFETY: `current_cpu.idle_power_thread` is initialized, this CPU's bootstrap `Thread` is
    // initialized, blocking is permitted because `Scheduler::set_curr_cpu_active(true)` above
    // cleared `blocking_disallowed()`, and no spinlocks or `ChainLockTransaction` are held.
    let result = unsafe {
        current_cpu.idle_power_thread.transition_offline_to_active(ZX_TIME_INFINITE_PAST)
    };

    // The first time a secondary CPU becomes active after boot the CPU power thread is already in
    // the active state. If the CPU power thread is not in its initial active state, it is being
    // returned to active from offline and needs to be revived to resume its normal function.
    if result.starting_state != IdlePowerState::Active {
        // SAFETY: `curr_cpu_num()` is a secondary CPU in `1..SMP_MAX_CPUS` and
        // `< PerCpu::processor_count()` whose idle/power thread was created by
        // `create_idle_thread`, halted while going offline (so it is not running on any CPU and
        // has no live `PreemptDisabledToken`), and no `ChainLockTransaction` is active.
        unsafe { revive_idle_power_thread(crate::arch_rs::curr_cpu_num()) };
    }

    // CAREFUL: This must happen after the idle/power thread is revived, since creating the DPC
    // thread can contend on VM locks and could cause this CPU to go idle.
    current_cpu.dpc_runner.init_for_current_cpu();

    // Remove ourselves from the Scheduler's bookkeeping.
    {
        let current_ptr = current_get();
        // SAFETY: Project only `current_ptr`'s `lock` field without forming a whole-struct
        // `&Thread` across `remove_first_thread(current_ptr)`. No `ChainLockProof`, `OwnerGuard`,
        // `OwnedSingleChainLockScope`, or `ThreadLockGuard` for `current_ptr` is live, and the
        // returned `&ChainLock` is only passed to `single_chain_lock_guard!`.
        let lock: &ChainLock = unsafe { (*Thread::lock_ptr(current_ptr)).as_chain_lock() };
        single_chain_lock_guard!(
            _guard,
            IRQ_SAVE_OPTION,
            lock,
            clt_tag!("thread_secondary_cpu_entry")
        );
        // SAFETY: `_guard` holds `current_ptr`'s lock with interrupts disabled in an active
        // `ChainLockTransaction`, `current_ptr` is this CPU's active first thread, no
        // whole-struct `&Thread` is live, and `queue_lock_` is not held.
        unsafe { scheduler::Scheduler::remove_first_thread(current_ptr) };
    }

    crate::kernel::mp::signal_curr_cpu_ready();

    // Exit from our bootstrap thread, and enter the scheduler on this cpu.
    // SAFETY: This secondary CPU's per-CPU state is initialized, `construct_first_thread` has
    // completed, the current bootstrap thread is a valid live non-idle kernel-only `Thread` (no
    // `user_thread` or active `DeferredDeleteScope`, so there is no scope to alias) in
    // `ThreadStateKind::Running`, blocking is permitted (enabled by `set_curr_cpu_active(true)`),
    // and no locks or `ChainLockTransaction` are held.
    unsafe { current_exit(0) }
}

/// Becomes an idle thread.
///
/// This function marks the current thread as the idle thread -- the one which executes when there
/// is nothing else to do. This function does not return. This is called once at boot on the first
/// CPU.
///
/// # Safety
///
/// Interrupts must be disabled, the caller must be the boot CPU's initial bootstrap thread (with
/// the boot CPU already marked active in the scheduler and preemption disabled once by
/// `construct_first_thread`), and no locks or `ChainLockTransaction` may be held.
pub unsafe fn current_become_idle() -> ! {
    debug_assert!(crate::arch_rs::ints_disabled());

    let t = current_get();
    let curr_cpu = crate::arch_rs::curr_cpu_num();

    {
        // Hold our own lock while we fix up our bookkeeping
        // SAFETY: Project only `t`'s `lock` field without forming a whole-struct `&Thread` across
        // `remove_first_thread(t)` or `unblock_idle(t)`, which mutate `t`'s `scheduler_state` via
        // raw pointers derived from `t`. No `ChainLockProof`, `OwnerGuard`,
        // `OwnedSingleChainLockScope`, or `ThreadLockGuard` for `t` is live, and the returned
        // `&ChainLock` is only passed to `single_chain_lock_guard!`.
        let lock: &ChainLock = unsafe { (*Thread::lock_ptr(t)).as_chain_lock() };
        single_chain_lock_guard!(
            _thread_guard,
            NO_IRQ_SAVE_OPTION,
            lock,
            clt_tag!("Thread::Current::BecomeIdle")
        );

        // Set our name
        let mut name_buf = [0u8; 16];
        let name = format_cpu_name(&mut name_buf, b"idle ", curr_cpu);
        // SAFETY: `t` is the boot CPU's live initial bootstrap thread, and `set_name_in_place`
        // writes only `(*t).name` via raw field projection without forming `&Thread`.
        unsafe { Thread::set_name_in_place(t, name) };

        // Mark ourselves as idle
        // `Relaxed` ordering suffices because `flags` is published by `_thread_guard` and
        // `queue_lock` in `unblock_idle` before any other CPU can observe this thread as idle.
        // SAFETY: `t` is the boot CPU's dedicated per-CPU idle/power thread transitioning to idle
        // once at boot; raw field projection avoids forming a whole-struct `&Thread`.
        unsafe { (*t).flags.fetch_or(THREAD_FLAG_IDLE) };

        // Now that we are the idle thread, make sure that we drop out of the
        // scheduler's bookkeeping altogether.
        // SAFETY: Interrupts are disabled, `_thread_guard` holds `t`'s lock in an active
        // `ChainLockTransaction`, `t` is the current CPU's active first thread (now marked idle
        // with single-CPU hard affinity from `initialize_first_thread`), no whole-struct `&Thread`
        // is live, and the current CPU's `queue_lock_` is not held.
        unsafe {
            scheduler::Scheduler::remove_first_thread(t);
            scheduler::unblock_idle(t);
            let ss = (*t).scheduler_state.get().cast::<scheduler::SchedulerState>();
            (*ss).state = ThreadStateKind::Running;
        }

        // Cpu must be marked active by now, indicate that it is idle as well.
        debug_assert!(scheduler::peek_is_active(curr_cpu));
        PerCpu::get_current().scheduler.set_idle(true);

        // Pend a preemption to ensure a reschedule.
        crate::arch_rs::set_blocking_disallowed(true);
        // SAFETY: `t` is the live current thread; raw field projection avoids forming `&Thread`.
        unsafe { (*t).preemption_state.preempt_set_pending(cpu_num_to_mask(curr_cpu)) };
        crate::arch_rs::set_blocking_disallowed(false);
    }

    // Re-enable interrupts, re-enable preemption, drop into our idle routine, and
    // never return.
    enable_ints();
    // SAFETY: `t` is the boot CPU's `'static` idle/power thread; `preempt_reenable()` pairs with
    // the `preempt_disable()` called in `construct_first_thread` for this initial thread, with no
    // `PreemptDisabledToken` live.
    unsafe { (*t).preemption_state.preempt_reenable() };
    // SAFETY: `t` is the boot CPU's live idle/power thread.
    debug_assert!(unsafe { (*t).preemption_state.preempt_is_enabled() });

    // SAFETY: This thread is now CPU 0's per-CPU kernel-only idle/power thread.
    unsafe { IdlePowerThread::run(core::ptr::null_mut()) }
}

/// Creates a thread around the current execution context on a secondary CPU.
///
/// `construct_first_thread::<false>` constructs a new `Thread` in place over `thread`, which leaves
/// its stack empty without tearing down whatever it held, so the caller must own the stack the CPU
/// runs on.
///
/// # Safety
///
/// - Interrupts must be disabled (`ints_disabled()`).
/// - On x86-64, `%gs.base` must be initialized to the calling CPU's `x86_percpu`; on ARM64 and
///   RISC-V, the architectural thread pointer must still point to the early-boot fake `arch_thread`
///   (or `thread` itself on RISC-V secondary CPUs).
/// - `thread` must be non-null, properly aligned to `align_of::<Thread>()`, and point to valid
///   storage for the calling secondary CPU's bootstrap `Thread`, not concurrently accessed on any
///   other CPU and not in `THREAD_LIST`, that remains pinned and live for as long as it stays
///   installed as the current thread / in `THREAD_LIST`.
/// - `PerCpu::initialize_secondaries_begin()` and [`thread_lists_init`] must have completed on the
///   boot CPU, and neither `Thread::get_list_lock()` nor any `ChainLockTransaction` may be held.
/// - On ARM64 and RISC-V (whenever `tpidr_el1`/`tp` is updated, i.e., not already pointing to
///   `thread` on RISC-V secondary CPUs), no call to [`current_get`] or
///   [`crate::arch_rs::get_current_thread`] may execute in the same post-inlining function as this
///   call (before or after), because this updates `tpidr_el1`/`tp` while those reads use
///   `options(pure, nomem)` (callers must isolate any post-init continuation behind an
///   `#[inline(never)]` boundary, e.g. `arm64_secondary_entry_post_thread_init`).
#[inline(never)]
pub unsafe fn secondary_cpu_init_early(thread: *mut Thread) {
    debug_assert!(crate::arch_rs::ints_disabled());
    debug_assert!(!thread.is_null() && thread.is_aligned());

    // At this point, the CPU isn't far enough along to allow threads to block. Set blocking
    // disallowed to catch bugs where code might block before we're ready.
    crate::arch_rs::set_blocking_disallowed(true);

    // SAFETY: Caller guarantees this runs on a secondary CPU with interrupts disabled after
    // `PerCpu::initialize_secondaries_begin()` has completed on the boot CPU.
    unsafe { PerCpu::initialize_secondary_finish() };

    let mut name_buf = [0u8; 16];
    let name = format_cpu_name(&mut name_buf, b"cpu_init ", crate::arch_rs::curr_cpu_num());
    // SAFETY: Interrupts are disabled, early arch thread-pointer / `%gs.base` state is valid,
    // `thread` is properly aligned writable pinned storage for this secondary CPU's bootstrap
    // `Thread`, `PerCpu::initialize_secondary_finish()` just completed, `thread_lists_init()`
    // completed on CPU 0, and no locks or `ChainLockTransaction` are held.
    // `secondary_cpu_init_early` is `#[inline(never)]`, neither it nor any callee inlined into it
    // calls `current_get` or `arch_rs::get_current_thread` (`ktrace::kernel_object!` outlines via
    // `#[inline(never)]` helpers), and the caller guarantees the same for its own post-inlining
    // function when `tpidr_el1`/`tp` is updated.
    unsafe { construct_first_thread::<false>(thread, name) };

    // Emitting the thread metadata usually happens during Thread::Resume(), however, cpu_init
    // threads are never resumed. Emit the metadata here so that the thread name is associated with
    // its tid.
    // SAFETY: `construct_first_thread` just constructed `thread` in place, and this CPU is
    // currently executing on it so it remains live for the duration of this call.
    let this = unsafe { &*thread };
    crate::ktrace::kernel_object!(
        "kernel:meta",
        this.tid(),
        ZX_OBJ_TYPE_THREAD,
        name,
        "process" => crate::ktrace::Koid(this.pid()),
        "job" => crate::ktrace::Koid(0),
    );
}
