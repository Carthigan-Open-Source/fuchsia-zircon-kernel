# Job

## NAME

job - Control a group of processes

## SYNOPSIS

A job is a group of [processes](process.md) and possibly other (child)
jobs. Jobs are used to track privileges to perform kernel operations (i.e., make
various syscalls, with various options), and track and limit basic resource
(e.g., memory, CPU) consumption. Every process belongs to a single job. All the
jobs on a Fuchsia system form a tree, with every job, except the root job,
belonging to a single (parent) job.

## DESCRIPTION

A job is an object consisting of the following:

+ a reference to a parent job
+ a set of child jobs (each of which has this job as its parent)
+ a set of member processes
+ a set of policies

Jobs allow "applications" that are composed of more than one process to be
controlled as a single entity.

For more information, see [Jobs](/docs/concepts/process/jobs.md).

### Signals

Jobs provide the following signals:

+ `ZX_JOB_TERMINATED` - Asserted when the job has terminated.
+ `ZX_JOB_NO_JOBS` - Asserted while the job has no child jobs.
+ `ZX_JOB_NO_PROCESSES` - Asserted while the job has no member processes.
+ `ZX_JOB_SUSPENDED` *(Experimental)* - Asserted while the job is suspended via
  [`zx_job_suspend()`] (directly or through an ancestor job) and every thread
  in its subtree is quiescent. Cleared on the job and any descendant jobs not
  covered by another suspend token before [`zx_handle_close()`] on the last
  covering suspend token returns, and remains asserted on a terminated job until
  the last covering suspend token closes.

## SYSCALLS

 - [`zx_job_create()`] - create a new child job.
 - [`zx_job_set_critical()`] - set a process as critical to a job.
 - [`zx_job_set_policy()`] - set policy for new processes in the job.
 - [`zx_job_suspend()`] *(Experimental)* - suspend a job and all tasks in its
   subtree.
 - [`zx_process_create()`] - create a new process within a job.
 - [`zx_task_create_exception_channel()`] - listen for task exceptions
 - [`zx_task_kill()`] - cause a task to stop running.

[`zx_handle_close()`]: /reference/syscalls/handle_close.md
[`zx_job_create()`]: /reference/syscalls/job_create.md
[`zx_job_set_critical()`]: /reference/syscalls/job_set_critical.md
[`zx_job_set_policy()`]: /reference/syscalls/job_set_policy.md
[`zx_job_suspend()`]: /reference/syscalls/job_suspend.md
[`zx_process_create()`]: /reference/syscalls/process_create.md
[`zx_task_create_exception_channel()`]: /reference/syscalls/task_create_exception_channel.md
[`zx_task_kill()`]: /reference/syscalls/task_kill.md
