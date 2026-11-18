// Copyright 2016 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

#include "object/job_dispatcher.h"

#include <inttypes.h>
#include <lib/fit/function.h>
#include <lib/object-constants.h>
#include <stdio.h>
#include <zircon/assert.h>
#include <zircon/errors.h>
#include <zircon/syscalls/policy.h>
#include <zircon/types.h>

#include <fbl/alloc_checker.h>
#include <fbl/array.h>
#include <fbl/inline_array.h>
#include <fbl/ref_ptr.h>
#include <kernel/mutex.h>
#include <ktl/algorithm.h>
#include <ktl/type_traits.h>
#include <ktl/utility.h>
#include <object/dispatcher.h>
#include <object/job_policy.h>
#include <object/process_dispatcher.h>

#include <ktl/enforce.h>

static constexpr size_t kDebugExceptionateInlineCount = 4;

template <>
uint64_t JobDispatcher::ChildCountLocked<JobDispatcher>() const {
  return rust_job_dispatcher_job_count_locked(this);
}

template <>
uint64_t JobDispatcher::ChildCountLocked<ProcessDispatcher>() const {
  return rust_job_dispatcher_process_count_locked(this);
}

template <typename T, typename Fn>
zx_status_t JobDispatcher::TakeEachChildLocked(Fn func) {
  if constexpr (ktl::is_same_v<T, JobDispatcher>) {
    return rust_job_dispatcher_take_each_child_job_locked(
        this, &func, [](void* ctx, JobDispatcher* child) -> zx_status_t {
          return (*static_cast<Fn*>(ctx))(fbl::ImportFromRawPtr(child));
        });
  } else {
    static_assert(ktl::is_same_v<T, ProcessDispatcher>);
    return rust_job_dispatcher_take_each_child_process_locked(
        this, &func, [](void* ctx, ProcessDispatcher* child) -> zx_status_t {
          return (*static_cast<Fn*>(ctx))(fbl::ImportFromRawPtr(child));
        });
  }
}

// Calls the provided |zx_status_t func(fbl::RefPtr<DISPATCHER_TYPE>)|
// function on all live children of type |T|. Stops iterating early if |func|
// returns a value other than ZX_OK, returning that value from this method.
// |get_lock()| must be held when calling this method, and it will still be held
// while the callback is called.
//
// The returned |LiveRefsArray| needs to be destructed when |get_lock()| is not
// held anymore. The recommended pattern is:
//
//  LiveRefsArray refs;
//  {
//      Guard<CriticalMutex> guard{get_lock()};
//      refs = ForEachChildInLocked(...);
//  }
//
template <typename T, typename Fn>
JobDispatcher::LiveRefsArray<T> JobDispatcher::ForEachChildInLocked(zx_status_t* result, Fn func) {
  const uint64_t count = ChildCountLocked<T>();

  if (!count) {
    *result = ZX_OK;
    return LiveRefsArray<T>();
  }

  fbl::AllocChecker ac;
  LiveRefsArray<T> refs(new (&ac) fbl::RefPtr<T>[count], count);
  if (!ac.check()) {
    *result = ZX_ERR_NO_MEMORY;
    return LiveRefsArray<T>();
  }

  size_t ix = 0;

  *result = TakeEachChildLocked<T>([&ix, &refs, &func](fbl::RefPtr<T>&& cref) {
    zx_status_t result = func(cref);
    // As part of our contract with ForEachChildKeepAliveInLocked we must not
    // destroy the |cref| we were given, as it might be the last reference to
    // the object. Therefore we keep the reference alive in the |refs| array
    // and pass the responsibility of releasing them outside the lock to the
    // caller.
    refs[ix++] = ktl::move(cref);
    return result;
  });
  return refs;
}

JobDispatcher::JobDispatcher(fbl::RefPtr<JobDispatcher> parent, const JobPolicy& policy)
    : Dispatcher(ZX_JOB_NO_PROCESSES | ZX_JOB_NO_JOBS | ZX_JOB_NO_CHILDREN),
      kill_on_oom_(false),
      policy_(policy),
      exceptionate_(ZX_EXCEPTION_CHANNEL_TYPE_JOB) {
  DISPATCHER_VERIFY_OFFSET(JobDispatcher, kJobDispatcherStateOffset);
  rust_job_dispatcher_state_init(&opaque_storage_, fbl::ExportToRawPtr(&parent));
}

JobDispatcher::~JobDispatcher() {
  // Leave the job tree while this job is still a complete object: until it is unlinked from the
  // parent's child list, a tree walk holding the parent's lock may still reach it. Only then can
  // the state be destroyed, which requires exclusive access to it.
  rust_job_dispatcher_leave_job_tree(this);
  rust_job_dispatcher_state_destroy(&opaque_storage_);
}

Lock<CriticalMutex>* JobDispatcher::get_lock() const {
  return rust_job_dispatcher_state_get_lock(&opaque_storage_);
}

fbl::RefPtr<JobDispatcher> JobDispatcher::parent() const {
  return fbl::ImportFromRawPtr(rust_job_dispatcher_parent(this));
}

void JobDispatcher::ShutdownExceptionatesLocked() {
  exceptionate_.Shutdown();
  for (DebugExceptionate& debug_exceptionate : debug_exceptionates_) {
    debug_exceptionate.Shutdown();
  }
}

void JobDispatcher::AccumulateExitedProcessStatsLocked(const TaskRuntimeStats& stats) {
  exited_process_runtime_stats_ += stats;
}

JobPolicy JobDispatcher::GetPolicy() const {
  Guard<CriticalMutex> guard{AssertOrderedLock, get_lock(), LockOrder()};
  return policy_;
}

bool JobDispatcher::KillJobWithKillOnOOM() {
  // Get list of jobs with kill bit set.
  OOMBitJobArray oom_jobs;
  int count = 0;
  CollectJobsWithOOMBit(&oom_jobs, &count);
  if (count == 0) {
    printf("OOM: no jobs with kill_on_oom found\n");
    return false;
  }

  // Sort |oom_jobs| in descending order by max height.
  ktl::stable_sort(oom_jobs.begin(), oom_jobs.begin() + count,
                   [](const fbl::RefPtr<JobDispatcher>& a, const fbl::RefPtr<JobDispatcher>& b) {
                     return a->max_height() > b->max_height();
                   });

  // Kill lowest to highest until we find something to kill.
  for (int i = count - 1; i >= 0; --i) {
    auto& job = oom_jobs[i];
    if (job->Kill(ZX_TASK_RETCODE_OOM_KILL)) {
      char name[ZX_MAX_NAME_LEN];
      [[maybe_unused]] zx_status_t status = job->get_name(name);
      DEBUG_ASSERT(status == ZX_OK);
      printf("OOM: killing %" PRIu64 " '%s'\n", job->get_koid(), name);
      return true;
    }
  }

  printf("OOM: no job found to kill\n");
  return false;
}

void JobDispatcher::CollectJobsWithOOMBit(OOMBitJobArray* into, int* count) {
  // As CollectJobsWithOOMBit will recurse we need to give a lock order to the guard.
  Guard<CriticalMutex> guard{AssertOrderedLock, get_lock(), LockOrder()};

  if (kill_on_oom_) {
    if (*count >= static_cast<int>(into->size())) {
      printf("OOM: skipping some jobs, exceeded max count\n");
      return;
    }

    auto cref = ::fbl::MakeRefPtrUpgradeFromRaw(this, get_lock());
    if (!cref)
      return;
    (*into)[*count] = ktl::move(cref);
    *count += 1;
  }

  struct CollectCtx {
    OOMBitJobArray* into;
    int* count;
  } ctx{.into = into, .count = count};
  rust_job_dispatcher_for_each_raw_job_locked(this, &ctx, [](void* raw_ctx, JobDispatcher* child) {
    auto* c = static_cast<CollectCtx*>(raw_ctx);
    child->CollectJobsWithOOMBit(c->into, c->count);
  });
}

bool JobDispatcher::CanSetPolicy() const { return rust_job_dispatcher_can_set_policy_locked(this); }

zx_status_t JobDispatcher::SetBasicPolicy(uint32_t mode, const zx_policy_basic_v1_t* in_policy,
                                          size_t policy_count) {
  fbl::AllocChecker ac;
  fbl::InlineArray<zx_policy_basic_v2_t, kPolicyBasicInlineCount> policy(&ac, policy_count);
  if (!ac.check()) {
    return ZX_ERR_NO_MEMORY;
  }

  for (size_t ix = 0; ix != policy.size(); ++ix) {
    policy[ix].condition = in_policy[ix].condition;
    policy[ix].action = in_policy[ix].policy;
    policy[ix].flags = ZX_POL_OVERRIDE_DENY;
  }

  return SetBasicPolicy(mode, policy.get(), policy.size());
}

zx_status_t JobDispatcher::SetBasicPolicy(uint32_t mode, const zx_policy_basic_v2_t* in_policy,
                                          size_t policy_count) {
  Guard<CriticalMutex> guard{get_lock()};

  if (!CanSetPolicy()) {
    return ZX_ERR_BAD_STATE;
  }
  return policy_.AddBasicPolicy(mode, in_policy, policy_count);
}

zx_status_t JobDispatcher::SetTimerSlackPolicy(const zx_policy_timer_slack& policy) {
  Guard<CriticalMutex> guard{get_lock()};

  if (!CanSetPolicy()) {
    return ZX_ERR_BAD_STATE;
  }

  // Is the policy valid?
  if (policy.min_slack < 0) {
    return ZX_ERR_INVALID_ARGS;
  }
  slack_mode new_mode;
  switch (policy.default_mode) {
    case ZX_TIMER_SLACK_CENTER:
      new_mode = TIMER_SLACK_CENTER;
      break;
    case ZX_TIMER_SLACK_EARLY:
      new_mode = TIMER_SLACK_EARLY;
      break;
    case ZX_TIMER_SLACK_LATE:
      new_mode = TIMER_SLACK_LATE;
      break;
    default:
      return ZX_ERR_INVALID_ARGS;
  }

  const TimerSlack old_slack = policy_.GetTimerSlack();
  const zx_duration_t new_amount = ktl::max(old_slack.amount(), policy.min_slack);
  const TimerSlack new_slack(new_amount, new_mode);

  policy_.SetTimerSlack(new_slack);

  return ZX_OK;
}

bool JobDispatcher::EnumerateChildren(JobEnumerator* je) {
  AssertCanary();

  LiveRefsArray<JobDispatcher> jobs_refs;
  LiveRefsArray<ProcessDispatcher> proc_refs;

  zx_status_t result = ZX_OK;

  {
    Guard<CriticalMutex> guard{get_lock()};

    proc_refs = ForEachChildInLocked<ProcessDispatcher>(
        &result, [&](const fbl::RefPtr<ProcessDispatcher>& proc) { return ZX_OK; });
    if (result != ZX_OK) {
      return false;
    }

    jobs_refs = ForEachChildInLocked<JobDispatcher>(
        &result, [&](const fbl::RefPtr<JobDispatcher>& job) { return ZX_OK; });
  }

  // With the processes and jobs collected into their respective LiveRefsArrays, we can now invoke
  // the JobEnumerator callbacks on them. We perform this here, outside the lock, instead of
  // directly in the ForEachChildInLocked callbacks so that the callbacks are permitted to perform
  // user copies, or generally do actions that are not permitted whilst locks are held.
  for (auto& process : proc_refs) {
    if (process) {
      if (!je->OnProcess(&*process)) {
        return false;
      }
    }
  }
  for (auto& job : jobs_refs) {
    if (job) {
      if (!je->OnJob(&*job)) {
        return false;
      }
    }
  }

  return result == ZX_OK;
}

bool JobDispatcher::EnumerateChildrenRecursive(JobEnumerator* je) {
  AssertCanary();

  LiveRefsArray<JobDispatcher> jobs_refs;
  LiveRefsArray<ProcessDispatcher> proc_refs;

  zx_status_t result = ZX_OK;

  {
    // As EnumerateChildren will recurse we need to give a lock order to the guard.
    Guard<CriticalMutex> guard{AssertOrderedLock, get_lock(), LockOrder()};

    proc_refs = ForEachChildInLocked<ProcessDispatcher>(
        &result, [&](const fbl::RefPtr<ProcessDispatcher>& proc) {
          return je->OnProcess(proc.get()) ? ZX_OK : ZX_ERR_STOP;
        });
    if (result != ZX_OK) {
      return false;
    }

    jobs_refs =
        ForEachChildInLocked<JobDispatcher>(&result, [&](const fbl::RefPtr<JobDispatcher>& job) {
          if (!je->OnJob(job.get())) {
            return ZX_ERR_STOP;
          }
          // TODO(kulakowski): This recursive call can overflow the stack.
          return job->EnumerateChildrenRecursive(je) ? ZX_OK : ZX_ERR_STOP;
        });
  }

  return result == ZX_OK;
}

fbl::RefPtr<ProcessDispatcher> JobDispatcher::LookupProcessById(zx_koid_t koid) {
  AssertCanary();

  LiveRefsArray<ProcessDispatcher> proc_refs;

  fbl::RefPtr<ProcessDispatcher> found_proc;
  {
    Guard<CriticalMutex> guard{get_lock()};
    zx_status_t result;

    proc_refs =
        ForEachChildInLocked<ProcessDispatcher>(&result, [&](fbl::RefPtr<ProcessDispatcher> proc) {
          if (proc->get_koid() == koid) {
            found_proc = ktl::move(proc);
            return ZX_ERR_STOP;
          }
          return ZX_OK;
        });
  }
  return found_proc;  // Null if not found.
}

fbl::RefPtr<JobDispatcher> JobDispatcher::LookupJobById(zx_koid_t koid) {
  AssertCanary();

  LiveRefsArray<JobDispatcher> jobs_refs;

  fbl::RefPtr<JobDispatcher> found_job;
  {
    Guard<CriticalMutex> guard{get_lock()};
    zx_status_t result;

    jobs_refs = ForEachChildInLocked<JobDispatcher>(&result, [&](fbl::RefPtr<JobDispatcher> job) {
      if (job->get_koid() == koid) {
        found_job = ktl::move(job);
        return ZX_ERR_STOP;
      }
      return ZX_OK;
    });
  }
  return found_job;  // Null if not found.
}

zx_status_t JobDispatcher::get_name(char (&out_name)[ZX_MAX_NAME_LEN]) const {
  AssertCanary();

  name_.get(ZX_MAX_NAME_LEN, out_name);
  return ZX_OK;
}

zx_status_t JobDispatcher::set_name(const char* name, size_t len) {
  AssertCanary();

  return name_.set(name, len);
}

zx_status_t JobDispatcher::ForEachDebugExceptionate(
    fit::inline_function<void(Exceptionate*)> func) {
  Guard<CriticalMutex> guard{get_lock()};
  // Remove disconnected exceptionates and get the count.
  size_t count = 0;
  for (auto it = debug_exceptionates_.begin(); it.IsValid();) {
    if (!it->HasValidChannel()) {
      debug_exceptionates_.erase(it++);
    } else {
      it++;
      count++;
    }
  }
  if (count == 0) {
    return ZX_OK;
  }
  fbl::AllocChecker ac;
  fbl::InlineArray<fbl::RefPtr<DebugExceptionate>, kDebugExceptionateInlineCount> snapshot(&ac,
                                                                                           count);
  if (!ac.check()) {
    return ZX_ERR_NO_MEMORY;
  }
  // Perform the snapshot.
  ktl::transform(
      debug_exceptionates_.begin(), debug_exceptionates_.end(), snapshot.get(),
      [](DebugExceptionate& debug_exceptionate) { return fbl::RefPtr(&debug_exceptionate); });
  guard.Release();
  ktl::for_each(snapshot.get(), snapshot.get() + count,
                [func = ktl::move(func)](const fbl::RefPtr<DebugExceptionate>& exceptionate) {
                  func(exceptionate.get());
                });
  return ZX_OK;
}

zx_status_t JobDispatcher::CreateDebugExceptionate(KernelHandle<ChannelDispatcher> channel_handle,
                                                   zx_rights_t thread_rights,
                                                   zx_rights_t process_rights) {
  Guard<CriticalMutex> guard{get_lock()};
  // Remove disconnected exceptionates.
  size_t count = 0;
  for (auto it = debug_exceptionates_.begin(); it.IsValid();) {
    if (!it->HasValidChannel()) {
      debug_exceptionates_.erase(it++);
    } else {
      it++;
      count++;
    }
  }
  if (count >= ZX_EXCEPTION_CHANNEL_JOB_DEBUGGER_MAX_COUNT) {
    return ZX_ERR_ALREADY_BOUND;
  }
  fbl::AllocChecker ac;
  auto exceptionate =
      fbl::MakeRefCountedChecked<DebugExceptionate>(&ac, ZX_EXCEPTION_CHANNEL_TYPE_JOB_DEBUGGER);
  if (!ac.check()) {
    return ZX_ERR_NO_MEMORY;
  }
  zx_status_t status =
      exceptionate->SetChannel(ktl::move(channel_handle), thread_rights, process_rights);
  if (status != ZX_OK) {
    return status;
  }
  debug_exceptionates_.push_back(ktl::move(exceptionate));
  return ZX_OK;
}

void JobDispatcher::set_kill_on_oom(bool value) {
  Guard<CriticalMutex> guard{get_lock()};
  kill_on_oom_ = value;
}

zx_info_job_t JobDispatcher::GetInfo() const {
  AssertCanary();

  Guard<CriticalMutex> guard{get_lock()};
  return {
      .return_code = rust_job_dispatcher_return_code_locked(this),
      .exited = rust_job_dispatcher_is_exited_locked(this),
      .kill_on_oom = kill_on_oom_,
      .debugger_attached = !debug_exceptionates_.is_empty(),
  };
}

TaskRuntimeStats JobDispatcher::GetTaskRuntimeStats() const {
  AssertCanary();
  Guard<CriticalMutex> guard{get_lock()};
  // Sample the exited process runtime stats inside the lock to ensure consistency with destructing
  // process dispatchers that are still in the process list.
  TaskRuntimeStats stats = exited_process_runtime_stats_;
  rust_job_dispatcher_for_each_raw_process_locked(
      this, &stats, [](void* ctx, const ProcessDispatcher* proc) {
        *static_cast<TaskRuntimeStats*>(ctx) += proc->GetTaskRuntimeStats();
      });
  return stats;
}
