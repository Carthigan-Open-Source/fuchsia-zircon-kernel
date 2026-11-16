// Copyright 2016 The Fuchsia Authors
// Copyright (c) 2008-2015 Travis Geiselbrecht
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

/**
 * @file
 * @brief  Kernel threading
 *
 * This file is the core kernel threading interface.
 */
#include "kernel/thread.h"

#include <assert.h>
#include <debug.h>
#include <lib/arch/intrin.h>
#include <lib/counters.h>
#include <lib/kconcurrent/chainlock.h>
#include <lib/kconcurrent/chainlock_transaction.h>
#include <lib/ktrace.h>
#include <lib/zircon-internal/macros.h>
#include <platform.h>
#include <stdio.h>
#include <stdlib.h>
#include <zircon/errors.h>
#include <zircon/types.h>

#include <arch/interrupt.h>
#include <arch/ops.h>
#include <arch/thread.h>
#include <kernel/auto_preempt_disabler.h>
#include <kernel/cpu.h>
#include <kernel/dpc.h>
#include <kernel/ffi.h>
#include <kernel/idle_power_thread.h>
#include <kernel/lazy_owned_wait_queue.h>
#include <kernel/lockdep.h>
#include <kernel/mp.h>
#include <kernel/percpu.h>
#include <kernel/scheduler.h>
#include <kernel/thread_ffi.h>
#include <ktl/atomic.h>
#include <lk/main.h>
#include <lockdep/lockdep.h>
#include <object/thread_dispatcher.h>
#include <vm/kstack.h>
#include <vm/vm.h>
#include <vm/vm_address_region.h>
#include <vm/vm_aspace.h>

#include <ktl/enforce.h>

// kernel counters.
// The counters below never decrease.
//
// counts the number of detached Threads that exited. Never decreases.
KCOUNTER(thread_detached_exit_count, "thread.detached_exit")

namespace {

// ConstructFirstThread() sets up the initial thread for each CPU from its
// running state.
//
// For the boot CPU, this must take care not to touch any global locks when
// invoked by early init code that runs before global ctors are called.  The
// thread_list is safe to mutate before global ctors are run.
//
// For secondary CPUs, this must use normal locking to guard both this Thread
// object and the thread_list.
//
// These two modes are represented by the template argument, which is a class
// of scoped guard objects that hold the necessary locks (or appear to).

class TA_SCOPED_CAP ConstructFirstThreadBootCpu {
 public:
  ConstructFirstThreadBootCpu() = delete;
  ConstructFirstThreadBootCpu(const ConstructFirstThreadBootCpu&) = delete;
  ConstructFirstThreadBootCpu operator=(const ConstructFirstThreadBootCpu&) = delete;

  // Appear to take all the locks that the secondary CPUs actually will.
  explicit ConstructFirstThreadBootCpu(Thread* t)
      TA_ACQ(Thread::get_list_lock(), chainlock_transaction_token, t->get_lock())
      : thread_{t} {}

  // This happens after the Thread has been fully initialized.
  ~ConstructFirstThreadBootCpu() TA_REL() { rust_thread_list_push_front(thread_); }

 private:
  Thread* thread_;
};

class TA_SCOPED_CAP ConstructFirstThreadSecondaryCpu {
 public:
  ConstructFirstThreadSecondaryCpu() = delete;
  ConstructFirstThreadSecondaryCpu(const ConstructFirstThreadSecondaryCpu&) = delete;
  ConstructFirstThreadBootCpu& operator=(const ConstructFirstThreadBootCpu&) = delete;

  // The guard members actually hold all the necessary locks.
  explicit ConstructFirstThreadSecondaryCpu(Thread* t)
      TA_ACQ(Thread::get_list_lock(), chainlock_transaction_token, t->get_lock())
      : thread_{t},
        thread_guard_{NoIrqSaveOption, t->get_lock(), CLT_TAG("thread_construct_first")} {}

  // This happens after the Thread has been fully initialized, with all the
  // locks still held.
  ~ConstructFirstThreadSecondaryCpu() TA_REL() { rust_thread_list_push_front(thread_); }

 private:
  Thread* thread_;
  Guard<SpinLock, IrqSave> list_guard_{&Thread::get_list_lock()};
  SingleChainLockGuard<ChainLockTransaction::StateOptions::NoIrqSave> thread_guard_;
};

template <class Guards>
void ConstructFirstThread(Thread* t, ktl::string_view name) {
  DEBUG_ASSERT(arch_ints_disabled());
  new (t) Thread(name);

  // Install the real thread pointer before any code that may consult
  // Thread::Current::Get(). Until this point the thread pointer refers to a
  // minimal fake arch_thread set up by early boot code (so that stack-protector
  // and safe-stack code can run), which is not a valid Thread.
  arch_thread_construct_first(t);

  Guards guard{t};

  t->set_detached(true);

  // Set up the scheduler state.
  Scheduler::InitializeFirstThread(t);

  // Start out with preemption disabled to avoid attempts to reschedule until
  // threading is fully enabled.  This simplifies code paths shared between
  // initialization and runtime (e.g. logging).  Preemption is enabled when the
  // idle thread for the current CPU is ready.
  t->preemption_state().PreemptDisable();
}

}  // namespace

WaitQueueCollection::ThreadState::~ThreadState() { DEBUG_ASSERT(blocking_wait_queue_ == nullptr); }

// Default constructor/destructor.
Thread::Thread() { rust_thread_callbacks_init(&migrate_fn_, &context_switch_fn_); }

Thread::~Thread() {
  // At this point, the thread must not be on the global thread list or migrate
  // list.
  DEBUG_ASSERT(!thread_list_node_.InContainer());
  DEBUG_ASSERT(!migrate_list_node_.InContainer());

  rust_thread_callbacks_drop(&migrate_fn_, &context_switch_fn_);

  // owned_wait_queues_ is a fbl:: list of unmanaged pointers.  It will debug
  // assert if it is not empty when it destructs; we do not need to do so
  // here.
}

Thread::Thread(ktl::string_view name) {
  rust_thread_callbacks_init(&migrate_fn_, &context_switch_fn_);
  set_name(name);

#if WITH_LOCK_DEP
  lockdep::SystemInitThreadLockState(&lock_state());
#endif
}

/**
 * @brief  Terminate the current thread
 *
 * Current thread exits with the specified return code.
 *
 * This function does not return.
 */
__NO_RETURN void Thread::Current::Exit(int retcode) {
  Thread* const current_thread = Thread::Current::Get();
  current_thread->canary_.Assert();
  DEBUG_ASSERT(!current_thread->IsIdle());

  if (ThreadDispatcher* user_thread = current_thread->user_thread()) {
    DEBUG_ASSERT(!arch_ints_disabled());
    user_thread->ExitingCurrent();
  }

  // Start by locking this thread, and setting the flag which indicates that it
  // can no longer be the owner of any OwnedWaitQueues in the system.  This will
  // ensure that the OWQ code no longer allows the thread to become the owner of
  // any queues.
  //
  AnnotatedAutoPreemptDisabler aapd;
  InterruptDisableGuard irqd;
  {
    SingleChainLockGuard guard{NoIrqSaveOption, current_thread->get_lock(),
                               CLT_TAG("Thread::Current::Exit deny WQ ownership")};
    current_thread->can_own_wait_queues_ = false;
  }

  // Now that that we can no longer own queues, we can disown any queues that we
  // currently happen to own.
  OwnedWaitQueue::DisownAllQueues(current_thread);

  // Now, to complete the exit operation, we must be holding this thread's lock in
  // addition to the global thread list lock.
  bool queue_free_dpc{false};
  {
    Guard<SpinLock, NoIrqSave> list_guard{&get_list_lock()};
    SingleChainLockGuard guard{NoIrqSaveOption, current_thread->get_lock(),
                               CLT_TAG("Thread::Current::Exit finish in list_guard")};

    // enter the dead state and finish any migration.
    Scheduler::RunInLockedCurrentScheduler([current_thread](Scheduler&) {
      ChainLockTransaction::AssertActive();
      current_thread->get_lock().AssertHeld();
      current_thread->set_death();
    });
    current_thread->task_state_.set_retcode(retcode);
    current_thread->CallMigrateFnLocked(Thread::MigrateStage::Exiting);

    // if we're detached, then do our teardown here
    if (current_thread->flags_.load(ktl::memory_order_relaxed) & THREAD_FLAG_DETACHED) {
      kcounter_add(thread_detached_exit_count, 1);

      // remove it from global lists and drop the global list lock.
      current_thread->EraseFromListsLocked();
      list_guard.Release();

      // Remember to queue a dpc to free the stack and, optionally, the thread
      // structure
      //
      // We are detached and will need to queue a DPC in order to clean up our
      // thread structure and stack after we are gone.  Queueing a DPC will
      // involve signaling the DPC thread, so we (technically) need to drop our
      // thread's lock and end our current chain lock transaction  before doing
      // so.
      //
      // Preemption is disabled, interrupts are off, and DPC threads always run
      // on the CPU they were queued from.  Because of this, we can be sure that
      // the DPC thread is not going to preempt us and free our stack out from
      // under us before we manage to complete our final reschedule and context
      // switch.
      //
      // TODO(johngro): I cannot think of a way where waking up a DPC thread
      // should result in us deadlocking in a lock cycle.  Logically, our
      // current thread is no longer visible to anyone.
      //
      // 1) We are the currently running thread in a scheduler which cannot
      //    currently reschedule (until we drop into our final reschedule).
      // 2) We are not in any wait queues.
      // 3) We have become disconnected from our ThreadDispatcher and all
      //    handles referring to it.
      //
      // Waking the DPC thread would involve holding the DPC thread's lock and
      // its wait queues lock in order to remove the thread from the queue,
      // followed by holding our schedulers lock to insert the DPC thread.
      //
      // In _theory_ it should be OK to use our existing ChainLockTransaction to
      // queue the DPC while holding our thread's lock.  If we can prove that
      // this is safe, it may be a good idea to come back here later and queue
      // the DPC while holding the thread's lock, just to simplify the structure
      // of the code around here.
      if (current_thread->stack_.base() ||
          (current_thread->flags_.load(ktl::memory_order_relaxed) & THREAD_FLAG_FREE_STRUCT)) {
        queue_free_dpc = true;
      }
    } else {
      // Looks like we didn't need the global list lock after all.  Drop it and
      // signal anyone who is waiting to join us.
      list_guard.Release();

      // Our thread is both running, and exiting.  It is not a member of any
      // wait queue, and cannot be rescheduled (preemption is disabled).  It
      // should not be possible for it to be involved in any lock cycles, so we
      // are free to keep trying to to wake our joiners until we finally
      // succeed.
      //
      // Do not drop our thread's lock here, we *must* hold it until after the
      // final reschedule is complete.  Failure to do this means that a joiner
      // thread might wake up and free our stack out from under us before our
      // final reschedule.
      //
      // TODO(johngro): TryWakeJoiners may need to lock a wait queue and more
      // than one thread in order to wake the current set of joiners.  We have
      // already finalized our transaction at this point, and are still holding
      // a lock.  Bending the rules here requires that we do something we really
      // don't want to be doing, which is to undo the Finalized state of the
      // transaction while we are still holding a lock.
      //
      // It would be *much* cleaner if we didn't have to do this.  We would
      // rather be in a position to drop our thread's lock and allow an
      // unconditional wake of our joiners instead.
      //
      // So, look introducing a new lock (the thread cleanup spinlock?) which
      // could provide us the protection we would need.  The idea would be:
      //
      // 1) Earlier in this function, obtain this new cleanup lock.
      // 2) When we get to here, drop the thread's lock for the wakeup
      //    operation.
      // 3) Once wakeup is complete, re-obtain the thread's lock.
      // 4) Drop the cleanup lock.
      // 5) Enter the final reschedule.
      //
      // On the joiner/cleanup side of things, the last joiner out of the door
      // would just need to:
      //
      // 1) Obtain the cleanup lock.
      // 2) Obtain the thread's lock.
      // 3) Drop all locks.  We have now synced up with everyone else and should
      //    be free to cleanup the memory now.
      ChainLockTransaction& active_clt = ChainLockTransaction::ActiveRef();
      active_clt.Restart(CLT_TAG("Thread::Current::Exit wake joiners"));
      while (current_thread->task_state_.TryWakeJoiners(ZX_OK) == false) {
        // Note, we are still holding the current thread's lock, so we cannot
        // fully relax the active CLT (which would demand that we hold zero
        // locks).  See the note above about potentially finding a way to be
        // able to drop the current thread's lock here.
        arch::Yield();
      }
    }

    if (!queue_free_dpc) {
      // Drop into the final reschedule while still holding our lock.  There
      // should be no coming back from this.  We may have gotten here because we
      // were still joinable, or because we were detached but had a statically
      // allocated stack/thread-struct, but either way, we don't need to drop and
      // re-acquire our thread's lock in order to finish exiting at this point.
      Scheduler::RescheduleInternal(current_thread);
      panic("somehow fell through thread_exit()\n");
    }
  }

  // It should not be possible to get to this point without needing to drop our
  // locks and queue a DPC to clean ourselves up.
  ASSERT(queue_free_dpc);
  Dpc free_dpc(&Thread::FreeDpc, current_thread);
  [[maybe_unused]] zx_status_t status = DpcRunner::Enqueue(free_dpc);
  DEBUG_ASSERT(status == ZX_OK);

  // Relock our thread one last time before dropping into our final reschedule
  // operation.
  SingleChainLockGuard guard{NoIrqSaveOption, current_thread->get_lock(),
                             CLT_TAG("Thread::Current::Exit final reschedule")};
  Scheduler::RescheduleInternal(current_thread);
  panic("somehow fell through thread_exit()\n");
}

/**
 * @brief  Initialize threading system
 *
 * This function is called once, from kmain()
 */
void thread_init_early() {
  DEBUG_ASSERT(arch_curr_cpu_num() == 0);

  // Initialize the thread lists. This needs to be done manually now, since initial thread code
  // manipulates the lists before global constructors are run.
  rust_thread_lists_init();

  // Init the boot percpu data.
  percpu::InitializeBoot();

  // create a thread to cover the current running state
  Thread* t = &percpu::Get(0).idle_power_thread.thread();
  ConstructFirstThread<ConstructFirstThreadBootCpu>(t, "bootstrap");
}

/**
 * @brief  Become an idle thread
 *
 * This function marks the current thread as the idle thread -- the one which
 * executes when there is nothing else to do.  This function does not return.
 * This thread is called once at boot on the first cpu.
 */
void Thread::Current::BecomeIdle() {
  DEBUG_ASSERT(arch_ints_disabled());

  Thread* t = Thread::Current::Get();
  cpu_num_t curr_cpu = arch_curr_cpu_num();

  {
    // Hold our own lock while we fix up our bookkeeping
    SingleChainLockGuard thread_guard{NoIrqSaveOption, t->get_lock(),
                                      CLT_TAG("Thread::Current::BecomeIdle")};

    // Set our name
    char name[16];
    snprintf(name, sizeof(name), "idle %u", curr_cpu);
    Thread::Current::SetName(name);

    // Mark ourself as idle
    t->flags_.fetch_or(THREAD_FLAG_IDLE, ktl::memory_order_relaxed);

    // Now that we are the idle thread, make sure that we drop out of the
    // scheduler's bookkeeping altogether.
    Scheduler::RemoveFirstThread(t);
    Scheduler::UnblockIdle(t);
    t->set_running();

    // Cpu must be marked active by now, indicate that it is idle as well.
    DEBUG_ASSERT(Scheduler::PeekIsActive(curr_cpu));
    Scheduler::Get()->SetIdle(true);

    // Pend a preemption to ensure a reschedule.
    arch_set_blocking_disallowed(true);
    t->preemption_state().PreemptSetPending();
    arch_set_blocking_disallowed(false);
  }

  // Re-enable interrupts, re-enable preemption, drop into our idle routine, and
  // never return.
  arch_enable_ints();
  t->preemption_state().PreemptReenable();
  DEBUG_ASSERT(t->preemption_state().PreemptIsEnabled());

  IdlePowerThread::Run(nullptr);
  __UNREACHABLE;
}

/**
 * @brief Create a thread around the current execution context, preserving |t|'s stack
 *
 * Prior to calling, |t->stack| must be properly constructed. See |vm_allocate_kstack|.
 */
void Thread::SecondaryCpuInitEarly() {
  DEBUG_ASSERT(arch_ints_disabled());
  DEBUG_ASSERT(stack_.base() != 0);
  DEBUG_ASSERT(IS_ROUNDED(this, alignof(Thread)));

  // At this point, the CPU isn't far enough along to allow threads to block. Set blocking
  // disallowed until to catch bugs where code might block before we're ready.
  arch_set_blocking_disallowed(true);

  percpu::InitializeSecondaryFinish();

  char name[16];
  snprintf(name, sizeof(name), "cpu_init %u", arch_curr_cpu_num());
  ConstructFirstThread<ConstructFirstThreadSecondaryCpu>(this, name);

  // Emitting the thread metadata usually happens during Thread::Resume(), however, cpu_init threads
  // are never resumed. Emit the metadata here so that the thread name is associated with its tid.
  KTRACE_KERNEL_OBJECT("kernel:meta", this->tid(), ZX_OBJ_TYPE_THREAD, this->name(),
                       ("process", ktrace::Koid(this->pid())), ("job", ktrace::Koid(0)));
}

/**
 * @brief The last routine called on the secondary cpu's bootstrap thread.
 */
void thread_secondary_cpu_entry() {
  DEBUG_ASSERT(arch_blocking_disallowed());

  Scheduler::SetCurrCpuActive(true);

  percpu& current_cpu = percpu::GetCurrent();

  // Signal the idle/power thread to transition to active but don't wait for it, since it cannot run
  // until this thread either blocks or exits below. The idle thread will run immediately upon exit
  // and complete the transition, if necessary.
  const IdlePowerThread::TransitionResult result =
      current_cpu.idle_power_thread.TransitionOfflineToActive(ZX_TIME_INFINITE_PAST);

  // The first time a secondary CPU becomes active after boot the CPU power thread is already in the
  // active state. If the CPU power thread is not in its initial active state, it is being returned
  // to active from offline and needs to be revived to resume its normal function.
  if (result.starting_state != IdlePowerThread::State::Active) {
    Thread::ReviveIdlePowerThread(arch_curr_cpu_num());
  }

  // CAREFUL: This must happen after the idle/power thread is revived, since creating the DPC thread
  // can contend on VM locks and could cause this CPU to go idle.
  current_cpu.dpc_runner.InitForCurrentCpu();

  // Remove ourselves from the Scheduler's bookkeeping.
  {
    Thread& current = *Thread::Current::Get();
    SingleChainLockGuard guard{IrqSaveOption, current.get_lock(),
                               CLT_TAG("thread_secondary_cpu_entry")};
    Scheduler::RemoveFirstThread(&current);
  }

  mp_signal_curr_cpu_ready();

  // Exit from our bootstrap thread, and enter the scheduler on this cpu.
  Thread::Current::Exit(0);
}

/**
 * @brief Create an idle thread for a secondary CPU
 */
Thread* Thread::CreateIdleThread(cpu_num_t cpu_num) {
  DEBUG_ASSERT(cpu_num != 0 && cpu_num < SMP_MAX_CPUS);

  char name[16];
  snprintf(name, sizeof(name), "idle %u", cpu_num);

  Thread* t = Thread::CreateEtc(&percpu::Get(cpu_num).idle_power_thread.thread(), name,
                                IdlePowerThread::Run, nullptr,
                                SchedulerState::BaseProfile{IDLE_PRIORITY}, nullptr);
  if (t == nullptr) {
    return t;
  }

  {
    SingleChainLockGuard guard{IrqSaveOption, t->get_lock(), CLT_TAG("Thread::CreateIdleThread")};

    t->flags_.fetch_or(THREAD_FLAG_IDLE | THREAD_FLAG_DETACHED, ktl::memory_order_relaxed);
    t->scheduler_state_.hard_affinity_ = cpu_num_to_mask(cpu_num);

    Scheduler::UnblockIdle(t);
  }
  return t;
}

void Thread::ReviveIdlePowerThread(cpu_num_t cpu_num) {
  DEBUG_ASSERT(cpu_num != 0 && cpu_num < SMP_MAX_CPUS);
  Thread* thread = &percpu::Get(cpu_num).idle_power_thread.thread();

  SingleChainLockGuard guard{IrqSaveOption, thread->get_lock(),
                             CLT_TAG("Thread::ReviveIdlePowerThread")};

  DEBUG_ASSERT(thread->flags() & THREAD_FLAG_IDLE);
  DEBUG_ASSERT(thread->scheduler_state().hard_affinity() == cpu_num_to_mask(cpu_num));
  DEBUG_ASSERT(thread->task_state().entry() == IdlePowerThread::Run);

  arch_thread_initialize(thread, reinterpret_cast<vaddr_t>(rust_thread_trampoline));
  thread->preemption_state().Reset();
}
