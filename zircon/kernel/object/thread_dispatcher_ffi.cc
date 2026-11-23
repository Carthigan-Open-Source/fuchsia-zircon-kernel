// Copyright 2026 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

#include <lib/object-constants.h>

#include <fbl/alloc_checker.h>
#include <kernel/ffi.h>
#include <object/process_dispatcher.h>
#include <object/thread_dispatcher.h>

static_assert(sizeof(ThreadDispatcher::CoreThreadObservation) == 2 * sizeof(uintptr_t));
static_assert(alignof(ThreadDispatcher::CoreThreadObservation) == alignof(uintptr_t));

extern "C" {

// TODO(https://fxbug.dev/537458631): Remove the annotations once cross-language inlining works.
FFI_ALWAYS_INLINE uintptr_t
cpp_thread_dispatcher_blocking_futex_id(const ThreadDispatcher* thread) {
  return thread->blocking_futex_id().get();
}

// TODO(https://fxbug.dev/537458631): Remove the annotations once cross-language inlining works.
FFI_ALWAYS_INLINE void cpp_thread_dispatcher_set_blocking_futex_id(ThreadDispatcher* thread,
                                                                   uintptr_t id) {
  thread->set_blocking_futex_id(FutexId(id));
}

// TODO(https://fxbug.dev/537458631): Remove the annotations once cross-language inlining works.
FFI_ALWAYS_INLINE bool cpp_thread_dispatcher_lock_acquire(ThreadDispatcher* thread)
    TA_NO_THREAD_SAFETY_ANALYSIS {
  return thread->get_lock()->lock().Acquire() == CriticalMutex::ShouldClear::Yes;
}

// TODO(https://fxbug.dev/537458631): Remove the annotations once cross-language inlining works.
FFI_ALWAYS_INLINE void cpp_thread_dispatcher_lock_release(
    ThreadDispatcher* thread, bool should_clear) TA_NO_THREAD_SAFETY_ANALYSIS {
  thread->get_lock()->lock().Release(should_clear ? CriticalMutex::ShouldClear::Yes
                                                  : CriticalMutex::ShouldClear::No);
}

// TODO(https://fxbug.dev/537458631): Remove the annotations once cross-language inlining works.
FFI_ALWAYS_INLINE void cpp_thread_dispatcher_observe_core_thread(
    ThreadDispatcher* thread, ffi::Uninitialized<ThreadDispatcher::CoreThreadObservation>* out_obs)
    TA_NO_THREAD_SAFETY_ANALYSIS {
  out_obs->Initialize(thread->ObserveCoreThread());
}

// TODO(https://fxbug.dev/537458631): Remove the annotations once cross-language inlining works.
FFI_ALWAYS_INLINE void cpp_thread_dispatcher_release_core_thread_observation(
    ThreadDispatcher::CoreThreadObservation* obs) TA_NO_THREAD_SAFETY_ANALYSIS {
  obs->Release();
}

zx_status_t cpp_thread_dispatcher_alloc(
    ProcessDispatcher* process, ffi::Uninitialized<KernelHandle<ThreadDispatcher>>* out_handle) {
  fbl::RefPtr<ProcessDispatcher> process_ref = fbl::ImportFromRawPtr(process);
  fbl::AllocChecker ac;
  auto user_thread = fbl::AdoptRef(new (&ac) ThreadDispatcher(ktl::move(process_ref)));
  if (!ac.check()) {
    return ZX_ERR_NO_MEMORY;
  }
  out_handle->Initialize(KernelHandle<ThreadDispatcher>(ktl::move(user_thread)));
  return ZX_OK;
}

// TODO(https://fxbug.dev/537458631): Remove the annotations once cross-language inlining works.
FFI_ALWAYS_INLINE void cpp_thread_dispatcher_set_core_thread(ThreadDispatcher* thread,
                                                             Thread* core_thread) {
  thread->set_core_thread(core_thread);
}

// |core_thread_| is TA_GUARDED(get_lock()), and every caller of this shim reads it while holding
// that lock -- but it holds it from Rust, through a ksync guard rather than a C++ Guard, so
// Clang's analysis cannot see the acquisition and would reject the access. The suppression is
// scoped to this shim, which is exactly the seam the analysis cannot cross; the accessor it
// calls keeps its TA_REQ.
//
// TODO(https://fxbug.dev/537458631): Remove the annotations once cross-language inlining works.
FFI_ALWAYS_INLINE Thread* cpp_thread_dispatcher_get_core_thread(const ThreadDispatcher* thread)
    TA_NO_THREAD_SAFETY_ANALYSIS {
  return thread->core_thread();
}

// TODO(https://fxbug.dev/537458631): Remove the annotations once cross-language inlining works.
FFI_ALWAYS_INLINE void cpp_thread_dispatcher_set_user_entry(ThreadDispatcher* thread,
                                                            const UserEntryState* entry) {
  thread->set_user_entry(*entry);
}

// TODO(https://fxbug.dev/537458631): Remove the annotations once cross-language inlining works.
FFI_ALWAYS_INLINE void cpp_thread_dispatcher_set_is_initial_thread(ThreadDispatcher* thread,
                                                                   bool is_initial_thread) {
  thread->set_is_initial_thread(is_initial_thread);
}

// TODO(https://fxbug.dev/537458631): Remove the annotations once cross-language inlining works.
FFI_ALWAYS_INLINE int cpp_thread_start_routine_entry(void* thread) {
  return ThreadDispatcher::StartRoutine(thread);
}

// TRANSITIONAL: while `core_thread_` remains a C++ field. The core thread spinlock already lives
// in the Rust ThreadDispatcherState and is resolved back here so the clear happens under it.
// TODO(https://fxbug.dev/537458631): Remove the annotations once cross-language inlining works.
FFI_ALWAYS_INLINE void cpp_thread_dispatcher_reset_core_thread(ThreadDispatcher* thread)
    TA_REQ(thread->get_lock()) {
  DEBUG_ASSERT(thread->core_thread_ != nullptr);
  auto* core_thread_lock =
      static_cast<Lock<SpinLock>*>(rust_thread_dispatcher_get_core_thread_lock(thread));
  Guard<SpinLock, IrqSave> core_thread_guard{core_thread_lock};
  thread->core_thread_ = nullptr;
}

}  // extern "C"
