// Copyright 2016 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

#ifndef ZIRCON_KERNEL_OBJECT_INCLUDE_OBJECT_JOB_DISPATCHER_H_
#define ZIRCON_KERNEL_OBJECT_INCLUDE_OBJECT_JOB_DISPATCHER_H_

#include <lib/fit/function.h>
#include <lib/object-constants.h>
#include <stddef.h>
#include <stdint.h>
#include <zircon/assert.h>
#include <zircon/rights.h>
#include <zircon/types.h>

#include <fbl/array.h>
#include <fbl/intrusive_double_list.h>
#include <fbl/name.h>
#include <fbl/ref_counted.h>
#include <fbl/ref_ptr.h>
#include <kernel/ffi.h>
#include <kernel/mutex.h>
#include <ktl/array.h>
#include <object/dispatcher.h>
#include <object/exceptionate.h>
#include <object/handle.h>
#include <object/job_policy.h>
#include <object/process_dispatcher.h>

#include "zircon/syscalls/object.h"

// Job signal that is active when a job has no children (i.e., no child jobs and no child
// processes).
//
// TODO(https://fxbug.dev/42131457): This is a temporary signal that we don't want userspace using
// (yet?). Either expose this signal to userspace in "zircon/types.h", or remove this signal.
#define ZX_JOB_NO_CHILDREN __ZX_OBJECT_SIGNAL_6

// Assume the typical set-policy call has 8 items or less.
constexpr size_t kPolicyBasicInlineCount = 8;

// Interface for walking a job/process tree.
class JobEnumerator {
 public:
  // Visits a job. If OnJob returns false, the enumeration stops.
  virtual bool OnJob(JobDispatcher* job) { return true; }

  // Visits a process. If OnProcess returns false, the enumeration stops.
  virtual bool OnProcess(ProcessDispatcher* proc) { return true; }

 protected:
  virtual ~JobEnumerator() = default;
};

// These are declared ahead of the class because JobDispatcher befriends cpp_job_dispatcher_alloc
// and the transitional field shims, and a friend declaration requires the declaration it names to
// already be visible.
extern "C" {
// Allocates and constructs a JobDispatcher, returning it with an acquired reference (or null on
// allocation failure). The Rust JobDispatcher::create() and JobDispatcher::create_root_job() call
// this and then register the job with its parent. |parent| carries an acquired reference (or is
// null for the root job) and |policy| is copied.
JobDispatcher* cpp_job_dispatcher_alloc(JobDispatcher* parent, const JobPolicy* policy);
void cpp_job_dispatcher_shutdown_exceptionates_locked(JobDispatcher* job);
void cpp_job_dispatcher_accumulate_exited_process_stats_locked(JobDispatcher* job,
                                                               const TaskRuntimeStats* stats);

// TODO(adanis): Remove once remaining C++ callers of GetRootJobDispatcher() are ported to Rust.
JobDispatcher* rust_get_root_job_dispatcher();

// Rust FFI prototypes:
void rust_job_dispatcher_state_init(void* state, JobDispatcher* parent);
void rust_job_dispatcher_state_destroy(void* state);
Lock<CriticalMutex>* rust_job_dispatcher_state_get_lock(const void* state);
void rust_job_dispatcher_leave_job_tree(JobDispatcher* job);
zx_koid_t rust_job_dispatcher_get_related_koid(const JobDispatcher* job);
JobDispatcher* rust_job_dispatcher_parent(const JobDispatcher* job);
void rust_job_dispatcher_remove_child_process(JobDispatcher* job, ProcessDispatcher* process);
bool rust_job_dispatcher_kill(JobDispatcher* job, int64_t return_code);

// TODO(https://fxbug.dev/542282806): Remove these transitional prototypes once remaining C++
// methods move to Rust.
void rust_job_dispatcher_assert_canary(const JobDispatcher* job);
uint32_t rust_job_dispatcher_max_height(const JobDispatcher* job);
uint32_t rust_job_dispatcher_lock_order(const JobDispatcher* job);
bool rust_job_dispatcher_can_set_policy_locked(const JobDispatcher* job);
int64_t rust_job_dispatcher_return_code_locked(const JobDispatcher* job);
bool rust_job_dispatcher_is_exited_locked(const JobDispatcher* job);
size_t rust_job_dispatcher_job_count_locked(const JobDispatcher* job);
size_t rust_job_dispatcher_process_count_locked(const JobDispatcher* job);
zx_status_t rust_job_dispatcher_take_each_child_job_locked(
    JobDispatcher* job, void* ctx, zx_status_t (*func)(void* ctx, JobDispatcher* child));
zx_status_t rust_job_dispatcher_take_each_child_process_locked(
    JobDispatcher* job, void* ctx, zx_status_t (*func)(void* ctx, ProcessDispatcher* child));
void rust_job_dispatcher_for_each_raw_job_locked(JobDispatcher* job, void* ctx,
                                                 void (*func)(void* ctx, JobDispatcher* child));
void rust_job_dispatcher_for_each_raw_process_locked(const JobDispatcher* job, void* ctx,
                                                     void (*func)(void* ctx,
                                                                  const ProcessDispatcher* child));
}  // extern "C"

// C++ shell of the job dispatcher. Lifecycle state and operations live in the Rust JobDispatcher
// (object/job_dispatcher.rs); the remaining fields below migrate into it as their methods move to
// Rust.
class JobDispatcher final : public Dispatcher {
 public:
  ~JobDispatcher() final;

  // Dispatcher implementation.
  zx_obj_type_t get_type() const final { return ZX_OBJ_TYPE_JOB; }
  zx_koid_t get_related_koid() const final { return rust_job_dispatcher_get_related_koid(this); }
  fbl::RefPtr<JobDispatcher> parent() const;

  bool is_waitable() const final {
    return (ZX_DEFAULT_JOB_RIGHTS & ZX_RIGHT_WAIT) != 0;  // NOLINT(bugprone-signed-bitwise)
  }

  zx_status_t user_signal_self(uint32_t clear_mask, uint32_t set_mask) final {
    return UserSignalSelfSolo(this, clear_mask, set_mask, 0);
  }

  zx_status_t user_signal_peer(uint32_t clear_mask, uint32_t set_mask) final {
    return ZX_ERR_NOT_SUPPORTED;
  }

  // Job methods.
  [[nodiscard]] zx_status_t get_name(char (&out_name)[ZX_MAX_NAME_LEN]) const final;
  [[nodiscard]] zx_status_t set_name(const char* name, size_t len) final;
  uint32_t max_height() const { return rust_job_dispatcher_max_height(this); }

  void RemoveChildProcess(ProcessDispatcher* process) {
    DEBUG_ASSERT(process);
    rust_job_dispatcher_remove_child_process(this, process);
  }

  // Terminate the child processes and jobs. Returns |false| if the job is already
  // in the process of killing, or the children are already terminated. Regardless
  // of return value, the Job now will not accept new children and eventually
  // transitions to |DEAD|.  |return_code| can be obtained via ZX_INFO_JOB.
  bool Kill(int64_t return_code) { return rust_job_dispatcher_kill(this, return_code); }

  // Set basic policy. |mode| is is either ZX_JOB_POL_RELATIVE or ZX_JOB_POL_ABSOLUTE and
  // in_policy is an array of |count| elements.
  //
  // It is an error to set policy on a non-empty job, i.e. a job with one or more sub-jobs or
  // processes.

  // V1 flavor (on its way out)
  zx_status_t SetBasicPolicy(uint32_t mode, const zx_policy_basic_v1* in_policy,
                             size_t policy_count);
  // V2 flavor (on its way in)
  zx_status_t SetBasicPolicy(uint32_t mode, const zx_policy_basic_v2* in_policy,
                             size_t policy_count);

  // Set timer slack policy.
  //
  // |policy.min_slack| must be >= 0.
  //
  // |policy.default_mode| must be one of ZX_TIMER_SLACK_CENTER, ZX_TIMER_SLACK_EARLY,
  // ZX_TIMER_SLACK_LATE.
  //
  // It is an error to set policy on a non-empty job, i.e. a job with one or more sub-jobs or
  // processes.
  zx_status_t SetTimerSlackPolicy(const zx_policy_timer_slack& policy);

  JobPolicy GetPolicy() const TA_EXCL(get_lock());

  // Kills its lowest child job that has `kill_on_oom_` set.
  // Returns false if no alive child job had `kill_on_oom_` set.
  bool KillJobWithKillOnOOM();

  // Enumerates the direct (non recursive) children and invokes |je| methods on
  // each node. The |je| methods are invoked without the lock of this
  // JobDispatcher held, however a consistent atomic snapshot of children will
  // be given. Returns false if any methods of |je| return false; returns true
  // otherwise.
  bool EnumerateChildren(JobEnumerator* je);

  // Recursively walks the job/process tree and invokes |je| methods on each
  // node. The |je| methods are invoked with all parent |JobDispatcher| object
  // locks held. Returns false if any methods of |je| return false; returns true
  // otherwise.
  bool EnumerateChildrenRecursive(JobEnumerator* je) TA_EXCL(get_lock());

  fbl::RefPtr<ProcessDispatcher> LookupProcessById(zx_koid_t koid);
  fbl::RefPtr<JobDispatcher> LookupJobById(zx_koid_t koid);

  // It's safe to return a raw pointer because the exceptionate is only used by the threads under
  // the current job.
  Exceptionate* exceptionate() {
    AssertCanary();
    return &exceptionate_;
  }

  // Enumerate over a snapshot of debug exceptionates. |func| will be called without the lock held.
  zx_status_t ForEachDebugExceptionate(fit::inline_function<void(Exceptionate*)> func);

  // Create a new debug exceptionate. Possible errors are ZX_ERR_NO_MEMORY and ZX_ERR_ALREADY_BOUND.
  // Instead of return an exceptionate, this function calls SetChannel directly because it needs to
  // be protected by our lock.
  zx_status_t CreateDebugExceptionate(KernelHandle<ChannelDispatcher> channel_handle,
                                      zx_rights_t thread_rights, zx_rights_t process_rights);

  void set_kill_on_oom(bool value);

  zx_info_job_t GetInfo() const;

  // Aggregate the runtime for all processes that were previously running or are currently running
  // as children of this job.
  //
  // This includes runtime for threads that previously ran under those processes, but it does not
  // include runtime for child jobs.
  TaskRuntimeStats GetTaskRuntimeStats() const;
  zx_info_task_runtime_t GetRuntimeStats() const { return GetTaskRuntimeStats(); }

  uint32_t LockOrder() const { return rust_job_dispatcher_lock_order(this); }

 protected:
  // Exposes the job dispatcher lock, which is supplied by the Rust JobDispatcherState's KMutex, to
  // the generic Dispatcher machinery.
  Lock<CriticalMutex>* get_lock() const final;

 private:
  // JobDispatcher::DebugExceptionate is a specialization for Exceptionate because we allow
  // multiple debug exception channels on a job. Rather than being statically owned, its lifecycle
  // is dynamically managed by CreateDebugExceptionate().
  struct DebugExceptionate : public Exceptionate,
                             public fbl::RefCounted<DebugExceptionate>,
                             public fbl::DoublyLinkedListable<fbl::RefPtr<DebugExceptionate>> {
   public:
    using Exceptionate::Exceptionate;
  };

  template <typename T>
  using LiveRefsArray = fbl::Array<fbl::RefPtr<T>>;

  // The constructor and transitional field helpers stay private. They are only reachable through
  // these shims, and friendship does not follow the caller across the FFI boundary, so the shims
  // themselves are the friends rather than the Rust code that calls them.
  friend JobDispatcher* cpp_job_dispatcher_alloc(JobDispatcher* parent, const JobPolicy* policy);
  friend void cpp_job_dispatcher_shutdown_exceptionates_locked(JobDispatcher* job);
  friend void cpp_job_dispatcher_accumulate_exited_process_stats_locked(
      JobDispatcher* job, const TaskRuntimeStats* stats);

  // Redeclared in class scope so TA_REQ can name the protected get_lock() method.
  friend bool rust_job_dispatcher_can_set_policy_locked(const JobDispatcher* job)
      TA_REQ(job->get_lock());
  friend int64_t rust_job_dispatcher_return_code_locked(const JobDispatcher* job)
      TA_REQ(job->get_lock());
  friend bool rust_job_dispatcher_is_exited_locked(const JobDispatcher* job)
      TA_REQ(job->get_lock());
  friend size_t rust_job_dispatcher_job_count_locked(const JobDispatcher* job)
      TA_REQ(job->get_lock());
  friend size_t rust_job_dispatcher_process_count_locked(const JobDispatcher* job)
      TA_REQ(job->get_lock());
  friend zx_status_t rust_job_dispatcher_take_each_child_job_locked(
      JobDispatcher* job, void* ctx, zx_status_t (*func)(void* ctx, JobDispatcher* child))
      TA_REQ(job->get_lock());
  friend zx_status_t rust_job_dispatcher_take_each_child_process_locked(
      JobDispatcher* job, void* ctx, zx_status_t (*func)(void* ctx, ProcessDispatcher* child))
      TA_REQ(job->get_lock());
  friend void rust_job_dispatcher_for_each_raw_job_locked(JobDispatcher* job, void* ctx,
                                                          void (*func)(void* ctx,
                                                                       JobDispatcher* child))
      TA_REQ(job->get_lock());
  friend void rust_job_dispatcher_for_each_raw_process_locked(
      const JobDispatcher* job, void* ctx, void (*func)(void* ctx, const ProcessDispatcher* child))
      TA_REQ(job->get_lock());

  JobDispatcher(fbl::RefPtr<JobDispatcher> parent, const JobPolicy& policy);

  JobDispatcher(const JobDispatcher&) = delete;
  JobDispatcher& operator=(const JobDispatcher&) = delete;

  void AssertCanary() const { rust_job_dispatcher_assert_canary(this); }

  void ShutdownExceptionatesLocked() TA_REQ(get_lock());
  void AccumulateExitedProcessStatsLocked(const TaskRuntimeStats& stats) TA_REQ(get_lock());

  template <typename T, typename Fn>
  __attribute__((warn_unused_result)) LiveRefsArray<T> ForEachChildInLocked(zx_status_t* result,
                                                                            Fn func)
      TA_REQ(get_lock());

  template <typename T, typename Fn>
  zx_status_t TakeEachChildLocked(Fn func) TA_REQ(get_lock());

  template <typename T>
  uint64_t ChildCountLocked() const TA_REQ(get_lock());

  bool CanSetPolicy() const TA_REQ(get_lock());

  using OOMBitJobArray = ktl::array<fbl::RefPtr<JobDispatcher>, 8>;

  // Collects all jobs with `kill_on_oom_` set up to the maximum fixed size of a
  // OOMBitJobArray array. RefPtrs stored in |into| must be released once the
  // corresponding job lock has been released. |count| is an in/out parameter
  // that must start at 0, and will indicate the number of elements in |into| on
  // return. |count| will not exceed the fixed capacity of OOMBitJobArray.
  void CollectJobsWithOOMBit(OOMBitJobArray* into, int* count);

  // Placed first after Dispatcher so kJobDispatcherStateOffset is invariant to lockdep. Currently
  // holds the canary, parent reference, max height, lifecycle state, return code, child job and
  // process lists, intrusive list nodes, and dispatcher lock.
  OpaqueStorage<kJobDispatcherStateSize, kJobDispatcherStateAlign> opaque_storage_;

  // The user-friendly job name. For debug purposes only. That
  // is, there is no mechanism to mint a handle to a job via this name.
  fbl::Name<ZX_MAX_NAME_LEN> name_;

  // The common |get_lock()| protects all members below.
  // TODO(cpu): The OOM kill system is incomplete, see https://fxbug.dev/42107677 for details.
  bool kill_on_oom_ TA_GUARDED(get_lock());

  JobPolicy policy_ TA_GUARDED(get_lock());

  Exceptionate exceptionate_;
  fbl::DoublyLinkedList<fbl::RefPtr<DebugExceptionate>> debug_exceptionates_ TA_GUARDED(get_lock());

  // Aggregated runtime stats for processes that have exited.
  TaskRuntimeStats exited_process_runtime_stats_ TA_GUARDED(get_lock());
};

extern "C" {
zx_status_t cpp_job_dispatcher_set_basic_policy_v1(JobDispatcher* job, uint32_t mode,
                                                   const zx_policy_basic_v1_t* policy,
                                                   size_t count);
zx_status_t cpp_job_dispatcher_set_basic_policy_v2(JobDispatcher* job, uint32_t mode,
                                                   const zx_policy_basic_v2_t* policy,
                                                   size_t count);
zx_status_t cpp_job_dispatcher_set_timer_slack_policy(JobDispatcher* job,
                                                      const zx_policy_timer_slack_t* policy);
void cpp_job_dispatcher_set_kill_on_oom(JobDispatcher* job, bool value);
bool cpp_job_dispatcher_kill_job_with_kill_on_oom(JobDispatcher* job);
void cpp_job_dispatcher_get_info(const JobDispatcher* job, zx_info_job_t* info_out);
zx_info_task_runtime_t cpp_job_dispatcher_get_runtime_stats(const JobDispatcher* job);
zx_status_t cpp_job_dispatcher_enumerate_children(const JobDispatcher* job, zx_koid_t* user_koids,
                                                  size_t max, bool is_jobs, size_t* out_count,
                                                  size_t* out_avail);
Exceptionate* cpp_job_dispatcher_exceptionate(JobDispatcher* job);
zx_status_t cpp_job_dispatcher_create_debug_exceptionate(JobDispatcher* job,
                                                         KernelHandle<ChannelDispatcher>* channel,
                                                         zx_rights_t thread_rights,
                                                         zx_rights_t process_rights);
JobDispatcher* cpp_job_dispatcher_lookup_job_by_id(JobDispatcher* job, zx_koid_t koid);
ProcessDispatcher* cpp_job_dispatcher_lookup_process_by_id(JobDispatcher* job, zx_koid_t koid);
void cpp_job_dispatcher_get_policy(const JobDispatcher* job,
                                   ffi::Uninitialized<JobPolicy>* out_policy);

typedef bool (*cpp_job_enumerator_on_job_fn)(void* ctx, JobDispatcher* job);
typedef bool (*cpp_job_enumerator_on_process_fn)(void* ctx, ProcessDispatcher* proc);
bool cpp_job_dispatcher_enumerate_children_recursive(JobDispatcher* job, void* ctx,
                                                     cpp_job_enumerator_on_job_fn on_job,
                                                     cpp_job_enumerator_on_process_fn on_process);
bool cpp_job_dispatcher_enumerate_direct_children(JobDispatcher* job, void* ctx,
                                                  cpp_job_enumerator_on_job_fn on_job,
                                                  cpp_job_enumerator_on_process_fn on_process);
}

// Returns the job that is the ancestor of all other tasks.
//
// TODO(adanis): Remove once remaining C++ callers are ported to Rust.
inline fbl::RefPtr<JobDispatcher> GetRootJobDispatcher() {
  return fbl::RefPtr<JobDispatcher>(rust_get_root_job_dispatcher());
}

#endif  // ZIRCON_KERNEL_OBJECT_INCLUDE_OBJECT_JOB_DISPATCHER_H_
