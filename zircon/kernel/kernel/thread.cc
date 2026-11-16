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
#include <lib/kconcurrent/chainlock.h>
#include <lib/kconcurrent/chainlock_transaction.h>
#include <lib/ktrace.h>
#include <stdio.h>
#include <zircon/types.h>

#include <arch/ops.h>
#include <arch/thread.h>
#include <kernel/cpu.h>
#include <kernel/dpc.h>
#include <kernel/idle_power_thread.h>
#include <kernel/lockdep.h>
#include <kernel/mp.h>
#include <kernel/percpu.h>
#include <kernel/scheduler.h>
#include <ktl/atomic.h>
#include <lockdep/lockdep.h>
#include <object/thread_dispatcher.h>

#include <ktl/enforce.h>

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
