// Copyright 2026 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

#include <arch.h>
#include <lib/arch/intrin.h>
#include <lib/crashlog.h>

#include <arch/arm64/arm64_ffi.h>
#include <arch/arm64/dap.h>
#include <arch/ops.h>
#include <kernel/ffi.h>
#include <kernel/thread.h>

// dap.rs defines the Rust `Arm64DapProcessorState` with this layout.
static_assert(sizeof(arm64_dap_processor_state) == 328);
static_assert(alignof(arm64_dap_processor_state) == 8);
static_assert(offsetof(arm64_dap_processor_state, r) == 0);
static_assert(offsetof(arm64_dap_processor_state, sp) == 248);
static_assert(offsetof(arm64_dap_processor_state, pc) == 256);
static_assert(offsetof(arm64_dap_processor_state, cpsr) == 264);
static_assert(offsetof(arm64_dap_processor_state, edscr) == 272);
static_assert(offsetof(arm64_dap_processor_state, esr_el1) == 280);
static_assert(offsetof(arm64_dap_processor_state, far_el1) == 288);
static_assert(offsetof(arm64_dap_processor_state, elr_el1) == 296);
static_assert(offsetof(arm64_dap_processor_state, esr_el2) == 304);
static_assert(offsetof(arm64_dap_processor_state, far_el2) == 312);
static_assert(offsetof(arm64_dap_processor_state, elr_el2) == 320);

extern "C" {

// TODO(https://fxbug.dev/537458631): Remove the annotations once cross-language inlining works.
FFI_ALWAYS_INLINE void cpp_arm64_get_tpidr_regs(uint64_t* tpidr_el0, uint64_t* tpidrro_el0) {
  *tpidr_el0 = __arm_rsr64("tpidr_el0");
  *tpidrro_el0 = __arm_rsr64("tpidrro_el0");
}

// TODO(https://fxbug.dev/537458631): Remove the annotations once cross-language inlining works.
FFI_ALWAYS_INLINE void cpp_arm64_set_tpidr_regs(uint64_t tpidr_el0, uint64_t tpidrro_el0) {
  __arm_wsr64("tpidr_el0", tpidr_el0);
  __arm_wsr64("tpidrro_el0", tpidrro_el0);
  Thread* thread = Thread::Current::Get();
  thread->arch().tpidr_el0 = tpidr_el0;
  thread->arch().tpidrro_el0 = tpidrro_el0;
}

// TODO(https://fxbug.dev/537458631): Remove the annotations once cross-language inlining works.
FFI_ALWAYS_INLINE void cpp_arm64_enter_restricted_tpidr(uint64_t tpidr_el0, bool is_arm32) {
  __arm_wsr64("tpidr_el0", tpidr_el0);
  if (is_arm32) {
    __arm_wsr64("tpidrro_el0", tpidr_el0);
  }
}

// TODO(https://fxbug.dev/537458631): Remove the annotations once cross-language inlining works.
FFI_ALWAYS_INLINE uint64_t cpp_arm64_get_tpidr_el0() { return __arm_rsr64("tpidr_el0"); }

// TODO(https://fxbug.dev/537458631): Remove the annotations once cross-language inlining works.
FFI_ALWAYS_INLINE void cpp_arm64_print_frame(const iframe_t* frame) { PrintFrame(*frame); }

// TODO(https://fxbug.dev/537458631): Remove the annotations once cross-language inlining works.
FFI_ALWAYS_INLINE void cpp_arm64_set_crashlog_regs(iframe_t* iframe, uint32_t esr, uint64_t far,
                                                   uint64_t tpidr_el0, uint64_t tpidr_el1,
                                                   uint64_t tpidrro_el0) {
  g_crashlog.regs.iframe = iframe;
  g_crashlog.regs.esr = esr;
  g_crashlog.regs.far = far;
  g_crashlog.regs.tpidr_el0 = tpidr_el0;
  g_crashlog.regs.tpidr_el1 = tpidr_el1;
  g_crashlog.regs.tpidrro_el0 = tpidrro_el0;
}

// TODO(https://fxbug.dev/537458631): Remove the annotations once cross-language inlining works.
FFI_ALWAYS_INLINE bool cpp_arm64_dap_is_enabled() { return arm64_dap_is_enabled(); }

// TODO(https://fxbug.dev/537458631): Remove the annotations once cross-language inlining works.
FFI_ALWAYS_INLINE zx_status_t cpp_arm64_dap_read_processor_state(cpu_num_t victim,
                                                                 arm64_dap_processor_state* state) {
  return arm64_dap_read_processor_state(victim, state);
}

// TODO(https://fxbug.dev/537458631): Remove the annotations once cross-language inlining works.
FFI_ALWAYS_INLINE void cpp_arm64_dap_processor_state_dump(const arm64_dap_processor_state* state,
                                                          FILE* fp) {
  state->Dump(fp);
}

}  // extern "C"

void ArchIdlePowerThread::EnterIdleState() { arch_enter_idle_state(); }
