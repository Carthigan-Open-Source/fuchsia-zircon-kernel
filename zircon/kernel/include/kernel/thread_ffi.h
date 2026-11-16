// Copyright 2026 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

#ifndef ZIRCON_KERNEL_INCLUDE_KERNEL_THREAD_FFI_H_
#define ZIRCON_KERNEL_INCLUDE_KERNEL_THREAD_FFI_H_

#include <lib/fxt/interned_string.h>
#include <lib/kconcurrent/chainlock.h>
#include <lib/kconcurrent/chainlock_transaction.h>
#include <stdint.h>
#include <zircon/compiler.h>
#include <zircon/types.h>

#include <arch/exception.h>
#include <fbl/macros.h>
#include <kernel/ffi.h>
#include <kernel/thread.h>

// A thread's lock, held with interrupts disabled for the life of the object: the
// SingleChainLockGuard{IrqSaveOption, thread->get_lock(), CLT_TAG(...)} that a C++ scope would
// hold, for Rust to keep in pinned storage. The transaction inside records its own address, so the
// object must not move between construction and destruction.
class ThreadLockGuard {
 public:
  ThreadLockGuard(Thread* thread,
                  ChainLockTransaction::CallsiteInfo callsite_info) TA_NO_THREAD_SAFETY_ANALYSIS
      : guard_{IrqSaveOption, thread->get_lock(), callsite_info} {}

  DISALLOW_COPY_ASSIGN_AND_MOVE(ThreadLockGuard);

 private:
  SingleChainLockGuard<ChainLockTransaction::StateOptions::IrqSave> guard_;
};

// TODO(https://fxbug.dev/537458631): Remove the annotations once cross-language inlining works.
__BEGIN_CDECLS

FFI_ALWAYS_INLINE void cpp_thread_lock_guard_init(ffi::Uninitialized<ThreadLockGuard>* guard,
                                                  Thread* thread, const fxt::InternedString* label,
                                                  uint32_t line);
FFI_ALWAYS_INLINE void cpp_thread_lock_guard_destroy(ThreadLockGuard* guard);
FFI_ALWAYS_INLINE cpu_mask_t cpp_scheduler_state_hard_affinity(const SchedulerState* state);
// TODO(https://fxbug.dev/537458631): Remove the annotations once cross-language inlining works.
FFI_ALWAYS_INLINE void* cpp_thread_get_list_lock();
// The global thread list (Thread::List), which stays a C++ object, for the Rust lifecycle methods.
// It is guarded by Thread::get_list_lock().
FFI_ALWAYS_INLINE void* cpp_thread_get_thread_list();
FFI_ALWAYS_INLINE Thread* cpp_thread_id_to_thread_slow(zx_koid_t tid);
FFI_ALWAYS_INLINE void cpp_thread_dump_tid(zx_koid_t tid, bool full);
FFI_ALWAYS_INLINE void cpp_thread_dump_tid_during_panic(zx_koid_t tid, bool full);
FFI_ALWAYS_INLINE void cpp_thread_dump_all(const char* match_owner, bool full);
FFI_ALWAYS_INLINE void cpp_thread_dump_all_during_panic(const char* match_owner, bool full);
FFI_ALWAYS_INLINE zx_instant_mono_t cpp_scheduler_state_finish_time(const SchedulerState* state);
void cpp_thread_signal_sample_stack(Timer* timer, zx_instant_mono_t now, void* session_id);
FFI_ALWAYS_INLINE VmAspace* cpp_thread_current_switch_aspace(VmAspace* aspace);

FFI_ALWAYS_INLINE zx_status_t cpp_thread_restricted_kick(Thread* thread);
FFI_ALWAYS_INLINE void cpp_thread_current_exit(int retcode) __NO_RETURN;
FFI_ALWAYS_INLINE void cpp_thread_current_kill();
FFI_ALWAYS_INLINE void cpp_thread_current_get_backtrace(Backtrace* out_bt);
FFI_ALWAYS_INLINE void cpp_thread_current_get_backtrace_with_fp(vaddr_t fp, Backtrace* out_bt);
FFI_ALWAYS_INLINE void cpp_thread_get_backtrace(Thread* thread, Backtrace* out_bt);
FFI_ALWAYS_INLINE void cpp_thread_dump(const Thread* thread, bool full);
FFI_ALWAYS_INLINE void cpp_thread_current_become_idle() __NO_RETURN;
FFI_ALWAYS_INLINE Thread* cpp_thread_create_idle_thread(cpu_num_t cpu_num);
void rust_thread_invoke_migrate_fn(void* ctx, Thread* thread, Thread::MigrateStage stage);
FFI_ALWAYS_INLINE void cpp_thread_set_migrate_fn(Thread* thread, void* ctx);
FFI_ALWAYS_INLINE void cpp_thread_clear_migrate_fn(Thread* thread);
void rust_thread_invoke_context_switch_fn(void* ctx);
FFI_ALWAYS_INLINE void cpp_thread_set_context_switch_fn(Thread* thread, void* ctx);
FFI_ALWAYS_INLINE void cpp_thread_clear_context_switch_fn(Thread* thread);

FFI_ALWAYS_INLINE void cpp_scoped_thread_exception_context_init(
    ffi::Uninitialized<ScopedThreadExceptionContext>* storage,
    const arch_exception_context_t* context);
FFI_ALWAYS_INLINE void cpp_scoped_thread_exception_context_destroy(
    ScopedThreadExceptionContext* context);

FFI_ALWAYS_INLINE Thread* cpp_thread_new(const char* name, size_t name_len);
FFI_ALWAYS_INLINE void cpp_thread_construct(ffi::Uninitialized<Thread>* storage, const char* name,
                                            size_t name_len);
FFI_ALWAYS_INLINE void cpp_thread_destroy(Thread* thread);
FFI_ALWAYS_INLINE void cpp_thread_delete(Thread* thread);
void cpp_thread_secondary_cpu_init_early(Thread* thread);
FFI_ALWAYS_INLINE void cpp_thread_current_dump_during_panic(bool full);
FFI_ALWAYS_INLINE void cpp_thread_process_pending_signals(GeneralRegsSource source, void* gregs);

// Signals a policy-kill of the current thread; used by ProcessDispatcher::enforce_basic_policy.
FFI_ALWAYS_INLINE void cpp_thread_current_signal_policy_kill();

FFI_ALWAYS_INLINE void cpp_thread_set_rseq_accessor(Thread* thread,
                                                    page_map::internal::Entry* entry,
                                                    zx_rseq_t* object);
FFI_ALWAYS_INLINE void cpp_thread_signal_check_restartable_sequence_if_needed(Thread* thread);

__END_CDECLS

#endif  // ZIRCON_KERNEL_INCLUDE_KERNEL_THREAD_FFI_H_
