// Copyright 2026 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

#include <arch/arm64/arm64_ffi.h>
#include <arch/arm64/dap.h>
#include <arch/ops.h>
#include <kernel/ffi.h>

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
