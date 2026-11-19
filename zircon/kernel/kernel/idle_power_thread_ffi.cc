// Copyright 2026 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

#include <lib/lazy_init/lazy_init.h>
#include <lib/wake-vector.h>

#include <kernel/ffi.h>

extern "C" {

void rust_resume_timer_wake_vector_get_diagnostics(
    wake_vector::WakeVector::Diagnostics& diagnostics_out);

void cpp_resume_timer_wake_vector_init();
const wake_vector::WakeEvent* cpp_resume_timer_wake_vector_get_wake_event();

}  // extern "C"

namespace {

// A bespoke wake vector used by the resume timer handler to wake the system when the resume boot
// time is reached.
struct ResumeTimerWakeVector : public wake_vector::WakeVector {
  ResumeTimerWakeVector() : WakeVector{&ResumeTimerWakeVector::wake_event}, wake_event{*this} {
    wake_event.Initialize();
  }
  ~ResumeTimerWakeVector() override { wake_event.Destroy(); }

  void GetDiagnostics(WakeVector::Diagnostics& diagnostics_out) const final {
    rust_resume_timer_wake_vector_get_diagnostics(diagnostics_out);
  }

  wake_vector::WakeEvent wake_event;
};

// Use LazyInit to sequence constructing this instance after global ctors initialize the global
// WakeEvent list. This instance is initialized by an init hook well before it can be used at
// runtime by IdlePowerThread::transition_all_active_to_suspend.
lazy_init::LazyInit<ResumeTimerWakeVector> g_resume_timer_wake_vector;

}  // namespace

extern "C" {

// TODO(https://fxbug.dev/537458631): Remove the annotations once cross-language inlining works.
FFI_ALWAYS_INLINE void cpp_resume_timer_wake_vector_init() {
  g_resume_timer_wake_vector.Initialize();
}

// TODO(https://fxbug.dev/537458631): Remove the annotations once cross-language inlining works.
FFI_ALWAYS_INLINE const wake_vector::WakeEvent* cpp_resume_timer_wake_vector_get_wake_event() {
  return &g_resume_timer_wake_vector->wake_event;
}

}  // extern "C"
